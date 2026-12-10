/*
 * goldboot-agent: runs commands and transfers files for goldboot while it
 * builds an image in a VM. It replaces an SSH server in guests that don't
 * have one yet (install media, Windows Setup). The registry reaches it only
 * through QEMU's user-mode port forward, so it has no authentication or
 * encryption: never run it on a network anyone else can reach.
 *
 * Usage: goldboot-agent [port]   (default 2222)
 *
 * Each connection carries one request. The agent first sends the 8-byte
 * greeting "GBAGENT" 0x01. Integers are big-endian; a string is a u32 length
 * followed by that many bytes (UTF-8).
 *
 *   'x' EXEC  u32 count, count x (string name, string value), string command
 *             Runs the command with the given environment variables added,
 *             through "/bin/sh -c" (POSIX) or "cmd.exe /d /s /c" (Windows),
 *             with stdin empty. Replies with any number of 'o' string
 *             (stdout) and 'e' string (stderr) frames, then 'x' i32 exit
 *             code.
 *   'p' PUT   string path, u32 mode, u64 size, size bytes
 *             Writes a file (mode is ignored on Windows). Replies 'k'.
 *   'g' GET   string path
 *             Replies 'd' u64 size, size bytes.
 *
 * Any request can instead be answered with 'f' string (an error message).
 *
 * Build it statically for each platform, e.g.
 *   cc -O2 -static -o agent-linux-amd64 agent.c
 *   x86_64-w64-mingw32-gcc -O2 -static -o agent-windows-amd64.exe agent.c -lws2_32
 */

#ifdef _WIN32
#define WIN32_LEAN_AND_MEAN
#include <winsock2.h>
#include <windows.h>
#ifdef _MSC_VER
#pragma comment(lib, "ws2_32.lib")
#endif
typedef SOCKET sock_t;
#define close_socket closesocket
#else
#include <arpa/inet.h>
#include <errno.h>
#include <fcntl.h>
#include <netinet/in.h>
#include <poll.h>
#include <signal.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <unistd.h>
typedef int sock_t;
#define INVALID_SOCKET (-1)
#define close_socket close
#endif

#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#define DEFAULT_PORT 2222
#define CHUNK 65536
/* Upper bounds that keep a corrupt request from exhausting memory */
#define MAX_STRING (64u * 1024 * 1024)
#define MAX_ENV 4096

static const char GREETING[8] = {'G', 'B', 'A', 'G', 'E', 'N', 'T', 1};

struct conn {
    sock_t s;
    /* Set once sending fails; a command still runs to completion */
    int dead;
};

static int send_all(struct conn *c, const void *buf, size_t len)
{
    const char *p = (const char *)buf;
    if (c->dead)
        return -1;
    while (len > 0) {
        int chunk = len > CHUNK ? CHUNK : (int)len;
        int n = send(c->s, p, chunk, 0);
        if (n <= 0) {
#ifndef _WIN32
            if (n < 0 && errno == EINTR)
                continue;
#endif
            c->dead = 1;
            return -1;
        }
        p += n;
        len -= (size_t)n;
    }
    return 0;
}

static int recv_all(struct conn *c, void *buf, size_t len)
{
    char *p = (char *)buf;
    while (len > 0) {
        int chunk = len > CHUNK ? CHUNK : (int)len;
        int n = recv(c->s, p, chunk, 0);
        if (n <= 0) {
#ifndef _WIN32
            if (n < 0 && errno == EINTR)
                continue;
#endif
            return -1;
        }
        p += n;
        len -= (size_t)n;
    }
    return 0;
}

static void put_u32(unsigned char *b, uint32_t v)
{
    b[0] = (unsigned char)(v >> 24);
    b[1] = (unsigned char)(v >> 16);
    b[2] = (unsigned char)(v >> 8);
    b[3] = (unsigned char)v;
}

static void put_u64(unsigned char *b, uint64_t v)
{
    put_u32(b, (uint32_t)(v >> 32));
    put_u32(b + 4, (uint32_t)v);
}

static uint32_t get_u32(const unsigned char *b)
{
    return ((uint32_t)b[0] << 24) | ((uint32_t)b[1] << 16) | ((uint32_t)b[2] << 8) | (uint32_t)b[3];
}

static int recv_u32(struct conn *c, uint32_t *v)
{
    unsigned char b[4];
    if (recv_all(c, b, 4))
        return -1;
    *v = get_u32(b);
    return 0;
}

static int recv_u64(struct conn *c, uint64_t *v)
{
    unsigned char b[8];
    if (recv_all(c, b, 8))
        return -1;
    *v = ((uint64_t)get_u32(b) << 32) | get_u32(b + 4);
    return 0;
}

/* Receive a string, NUL-terminated for convenience. */
static char *recv_string(struct conn *c)
{
    uint32_t len;
    char *s;
    if (recv_u32(c, &len) || len > MAX_STRING)
        return NULL;
    s = (char *)malloc((size_t)len + 1);
    if (!s)
        return NULL;
    if (recv_all(c, s, len)) {
        free(s);
        return NULL;
    }
    s[len] = '\0';
    return s;
}

/* Send a frame of the given tag holding a string. */
static void send_frame(struct conn *c, char tag, const void *data, uint32_t len)
{
    unsigned char head[5];
    head[0] = (unsigned char)tag;
    put_u32(head + 1, len);
    if (send_all(c, head, 5) == 0)
        send_all(c, data, len);
}

static void send_error(struct conn *c, const char *what, const char *detail)
{
    char msg[1024];
    snprintf(msg, sizeof msg, "%s: %s", what, detail);
    send_frame(c, 'f', msg, (uint32_t)strlen(msg));
}

static void send_exit(struct conn *c, int32_t code)
{
    unsigned char b[5];
    b[0] = 'x';
    put_u32(b + 1, (uint32_t)code);
    send_all(c, b, 5);
}

/* Receive and discard the given number of bytes. */
static int discard(struct conn *c, uint64_t size)
{
    char buf[4096];
    while (size > 0) {
        size_t n = size > sizeof buf ? sizeof buf : (size_t)size;
        if (recv_all(c, buf, n))
            return -1;
        size -= n;
    }
    return 0;
}

struct exec_request {
    uint32_t count;
    char **names;
    char **values;
    char *command;
};

static void free_exec_request(struct exec_request *r)
{
    uint32_t i;
    for (i = 0; i < r->count; i++) {
        if (r->names)
            free(r->names[i]);
        if (r->values)
            free(r->values[i]);
    }
    free(r->names);
    free(r->values);
    free(r->command);
}

static int recv_exec_request(struct conn *c, struct exec_request *r)
{
    uint32_t i;
    memset(r, 0, sizeof *r);
    if (recv_u32(c, &r->count) || r->count > MAX_ENV)
        return -1;
    r->names = (char **)calloc(r->count + 1, sizeof(char *));
    r->values = (char **)calloc(r->count + 1, sizeof(char *));
    if (!r->names || !r->values)
        return -1;
    for (i = 0; i < r->count; i++) {
        r->names[i] = recv_string(c);
        r->values[i] = recv_string(c);
        if (!r->names[i] || !r->values[i])
            return -1;
    }
    r->command = recv_string(c);
    return r->command ? 0 : -1;
}

#ifdef _WIN32

static wchar_t *widen(const char *s)
{
    int n = MultiByteToWideChar(CP_UTF8, 0, s, -1, NULL, 0);
    wchar_t *w;
    if (n <= 0)
        return NULL;
    w = (wchar_t *)malloc((size_t)n * sizeof(wchar_t));
    if (w && MultiByteToWideChar(CP_UTF8, 0, s, -1, w, n) <= 0) {
        free(w);
        return NULL;
    }
    return w;
}

/* Send an error for the last failed Windows call. */
static void send_last_error(struct conn *c, const char *what)
{
    char msg[512];
    DWORD code = GetLastError();
    if (!FormatMessageA(FORMAT_MESSAGE_FROM_SYSTEM | FORMAT_MESSAGE_IGNORE_INSERTS, NULL, code, 0, msg,
                        sizeof msg, NULL))
        snprintf(msg, sizeof msg, "error %lu", (unsigned long)code);
    send_error(c, what, msg);
}

/* The agent's environment with the request's variables added, as a block
 * for CreateProcessW; NULL when there are none. */
static wchar_t *environment_block(struct exec_request *r)
{
    wchar_t *current = GetEnvironmentStringsW();
    wchar_t **names = (wchar_t **)calloc(r->count + 1, sizeof(wchar_t *));
    wchar_t **values = (wchar_t **)calloc(r->count + 1, sizeof(wchar_t *));
    wchar_t *block = NULL, *out;
    const wchar_t *e;
    size_t size = 1;
    uint32_t i;

    if (!current || !names || !values)
        goto done;
    for (i = 0; i < r->count; i++) {
        names[i] = widen(r->names[i]);
        values[i] = widen(r->values[i]);
        if (!names[i] || !values[i])
            goto done;
        size += wcslen(names[i]) + wcslen(values[i]) + 2;
    }
    for (e = current; *e; e += wcslen(e) + 1)
        size += wcslen(e) + 1;

    block = (wchar_t *)malloc(size * sizeof(wchar_t));
    if (!block)
        goto done;
    out = block;
    for (e = current; *e; e += wcslen(e) + 1) {
        /* Leave out variables the request replaces. Entries starting with
         * '=' are the per-drive working directories. */
        int replaced = 0;
        const wchar_t *eq = wcschr(e + 1, L'=');
        size_t name_len = eq ? (size_t)(eq - e) : wcslen(e);
        for (i = 0; i < r->count; i++) {
            if (wcslen(names[i]) == name_len && _wcsnicmp(e, names[i], name_len) == 0)
                replaced = 1;
        }
        if (!replaced) {
            wcscpy(out, e);
            out += wcslen(e) + 1;
        }
    }
    for (i = 0; i < r->count; i++) {
        wcscpy(out, names[i]);
        out += wcslen(names[i]);
        *out++ = L'=';
        wcscpy(out, values[i]);
        out += wcslen(values[i]) + 1;
    }
    *out = L'\0';

done:
    if (current)
        FreeEnvironmentStringsW(current);
    for (i = 0; names && values && i < r->count; i++) {
        free(names[i]);
        free(values[i]);
    }
    free(names);
    free(values);
    return block;
}

/* Send whatever the pipe holds without blocking. Returns -1 at its end. */
static int forward_pipe(struct conn *c, HANDLE pipe, char tag, char *buf)
{
    DWORD available, n;
    if (!PeekNamedPipe(pipe, NULL, 0, NULL, &available, NULL))
        return -1;
    while (available > 0) {
        if (!ReadFile(pipe, buf, available > CHUNK ? CHUNK : available, &n, NULL) || n == 0)
            return -1;
        send_frame(c, tag, buf, n);
        available -= n;
    }
    return 0;
}

static void do_exec(struct conn *c)
{
    struct exec_request r;
    SECURITY_ATTRIBUTES sa;
    STARTUPINFOW si;
    PROCESS_INFORMATION pi;
    HANDLE out_r = NULL, out_w = NULL, err_r = NULL, err_w = NULL, in = INVALID_HANDLE_VALUE;
    wchar_t comspec[MAX_PATH], *command = NULL, *line = NULL, *env = NULL;
    char *buf = NULL;
    int out_open = 1, err_open = 1, exited = 0;
    DWORD code = 0;

    if (recv_exec_request(c, &r)) {
        free_exec_request(&r);
        return;
    }

    sa.nLength = sizeof sa;
    sa.lpSecurityDescriptor = NULL;
    sa.bInheritHandle = TRUE;
    if (!CreatePipe(&out_r, &out_w, &sa, 0) || !CreatePipe(&err_r, &err_w, &sa, 0)) {
        send_last_error(c, "pipe");
        goto done;
    }
    SetHandleInformation(out_r, HANDLE_FLAG_INHERIT, 0);
    SetHandleInformation(err_r, HANDLE_FLAG_INHERIT, 0);
    in = CreateFileW(L"NUL", GENERIC_READ, FILE_SHARE_READ | FILE_SHARE_WRITE, &sa, OPEN_EXISTING, 0, NULL);

    /* With /s and the command in quotes, cmd.exe runs everything between
     * the first and last quote as is, quotes included */
    if (!GetEnvironmentVariableW(L"ComSpec", comspec, MAX_PATH))
        wcscpy(comspec, L"cmd.exe");
    command = widen(r.command);
    buf = (char *)malloc(CHUNK);
    if (!command || !buf) {
        send_error(c, "exec", "out of memory");
        goto done;
    }
    line = (wchar_t *)malloc((wcslen(comspec) + wcslen(command) + 16) * sizeof(wchar_t));
    if (!line) {
        send_error(c, "exec", "out of memory");
        goto done;
    }
    wcscpy(line, L"\"");
    wcscat(line, comspec);
    wcscat(line, L"\" /d /s /c \"");
    wcscat(line, command);
    wcscat(line, L"\"");
    if (r.count > 0 && !(env = environment_block(&r))) {
        send_error(c, "exec", "invalid environment");
        goto done;
    }

    memset(&si, 0, sizeof si);
    si.cb = sizeof si;
    si.dwFlags = STARTF_USESTDHANDLES;
    si.hStdInput = in;
    si.hStdOutput = out_w;
    si.hStdError = err_w;
    if (!CreateProcessW(NULL, line, NULL, NULL, TRUE, CREATE_UNICODE_ENVIRONMENT, env, NULL, &si, &pi)) {
        send_last_error(c, "CreateProcess");
        goto done;
    }
    CloseHandle(pi.hThread);
    CloseHandle(out_w);
    CloseHandle(err_w);
    out_w = err_w = NULL;

    /* Forward output until the command exits and its output is drained.
     * Something it started in the background may hold the pipes open for
     * much longer, so don't wait for them to close. */
    for (;;) {
        int had_output = 0;
        DWORD before;
        if (out_open) {
            PeekNamedPipe(out_r, NULL, 0, NULL, &before, NULL);
            had_output |= before > 0;
            if (forward_pipe(c, out_r, 'o', buf))
                out_open = 0;
        }
        if (err_open) {
            PeekNamedPipe(err_r, NULL, 0, NULL, &before, NULL);
            had_output |= before > 0;
            if (forward_pipe(c, err_r, 'e', buf))
                err_open = 0;
        }
        if (exited && (!had_output || (!out_open && !err_open)))
            break;
        if (!exited)
            exited = WaitForSingleObject(pi.hProcess, had_output ? 0 : 50) == WAIT_OBJECT_0;
    }
    GetExitCodeProcess(pi.hProcess, &code);
    CloseHandle(pi.hProcess);
    send_exit(c, (int32_t)code);

done:
    if (out_r)
        CloseHandle(out_r);
    if (out_w)
        CloseHandle(out_w);
    if (err_r)
        CloseHandle(err_r);
    if (err_w)
        CloseHandle(err_w);
    if (in != INVALID_HANDLE_VALUE)
        CloseHandle(in);
    free(command);
    free(line);
    free(env);
    free(buf);
    free_exec_request(&r);
}

static void do_put(struct conn *c)
{
    char *path = recv_string(c);
    wchar_t *wpath;
    uint32_t mode;
    uint64_t size;
    HANDLE f;
    char *buf;

    if (!path || recv_u32(c, &mode) || recv_u64(c, &size)) {
        free(path);
        return;
    }
    wpath = widen(path);
    f = wpath ? CreateFileW(wpath, GENERIC_WRITE, 0, NULL, CREATE_ALWAYS, FILE_ATTRIBUTE_NORMAL, NULL)
              : INVALID_HANDLE_VALUE;
    if (f == INVALID_HANDLE_VALUE) {
        send_last_error(c, path);
        discard(c, size);
        goto done;
    }
    buf = (char *)malloc(CHUNK);
    while (buf && size > 0) {
        DWORD n = size > CHUNK ? CHUNK : (DWORD)size, written;
        if (recv_all(c, buf, n))
            break;
        if (!WriteFile(f, buf, n, &written, NULL) || written != n) {
            send_last_error(c, path);
            CloseHandle(f);
            discard(c, size - n);
            free(buf);
            goto done;
        }
        size -= n;
    }
    free(buf);
    CloseHandle(f);
    if (size == 0)
        send_frame(c, 'k', NULL, 0);
done:
    free(wpath);
    free(path);
}

static void do_get(struct conn *c)
{
    char *path = recv_string(c);
    wchar_t *wpath = path ? widen(path) : NULL;
    HANDLE f;
    LARGE_INTEGER size;
    unsigned char head[9];
    char *buf;
    uint64_t left;

    if (!path)
        return;
    f = wpath ? CreateFileW(wpath, GENERIC_READ, FILE_SHARE_READ | FILE_SHARE_WRITE, NULL, OPEN_EXISTING,
                            FILE_ATTRIBUTE_NORMAL, NULL)
              : INVALID_HANDLE_VALUE;
    if (f == INVALID_HANDLE_VALUE || !GetFileSizeEx(f, &size)) {
        send_last_error(c, path);
        goto done;
    }
    head[0] = 'd';
    put_u64(head + 1, (uint64_t)size.QuadPart);
    send_all(c, head, 9);
    buf = (char *)malloc(CHUNK);
    for (left = (uint64_t)size.QuadPart; buf && left > 0;) {
        DWORD n;
        if (!ReadFile(f, buf, left > CHUNK ? CHUNK : (DWORD)left, &n, NULL) || n == 0)
            break;
        if (send_all(c, buf, n))
            break;
        left -= n;
    }
    /* A file that shrank can't be completed; the client sees the connection
     * close early */
    free(buf);
done:
    if (f != INVALID_HANDLE_VALUE)
        CloseHandle(f);
    free(wpath);
    free(path);
}

#else /* POSIX */

static void do_exec(struct conn *c)
{
    struct exec_request r;
    int out[2] = {-1, -1}, err[2] = {-1, -1};
    int status = 0, exited = 0;
    char *buf = NULL;
    pid_t pid;
    uint32_t i;

    if (recv_exec_request(c, &r)) {
        free_exec_request(&r);
        return;
    }
    buf = (char *)malloc(CHUNK);
    if (!buf) {
        send_error(c, "exec", "out of memory");
        goto done;
    }
    if (pipe(out) || pipe(err)) {
        send_error(c, "pipe", strerror(errno));
        goto done;
    }

    pid = fork();
    if (pid < 0) {
        send_error(c, "fork", strerror(errno));
        goto done;
    }
    if (pid == 0) {
        int null = open("/dev/null", O_RDONLY);
        if (null >= 0)
            dup2(null, 0);
        dup2(out[1], 1);
        dup2(err[1], 2);
        if (null > 2)
            close(null);
        close(out[0]);
        close(out[1]);
        close(err[0]);
        close(err[1]);
        close(c->s);
        for (i = 0; i < r.count; i++)
            setenv(r.names[i], r.values[i], 1);
        /* The agent ignores SIGPIPE, and ignored signals survive exec */
        signal(SIGPIPE, SIG_DFL);
        execl("/bin/sh", "sh", "-c", r.command, (char *)NULL);
        _exit(127);
    }
    close(out[1]);
    close(err[1]);
    out[1] = err[1] = -1;

    /* Forward output until the command exits and its output is drained.
     * Something it started in the background may hold the pipes open for
     * much longer, so don't wait for them to close. */
    for (;;) {
        struct pollfd fds[2];
        int nfds = 0, ready, j;
        if (out[0] >= 0) {
            fds[nfds].fd = out[0];
            fds[nfds++].events = POLLIN;
        }
        if (err[0] >= 0) {
            fds[nfds].fd = err[0];
            fds[nfds++].events = POLLIN;
        }
        if (nfds == 0 && exited)
            break;

        ready = nfds ? poll(fds, (nfds_t)nfds, exited ? 0 : 100) : 0;
        if (ready < 0 && errno != EINTR)
            break;
        if (ready == 0 && exited)
            break;
        for (j = 0; ready > 0 && j < nfds; j++) {
            ssize_t n;
            int *fd;
            if (!(fds[j].revents & (POLLIN | POLLHUP | POLLERR)))
                continue;
            fd = fds[j].fd == out[0] ? &out[0] : &err[0];
            n = read(*fd, buf, CHUNK);
            if (n > 0) {
                send_frame(c, fd == &out[0] ? 'o' : 'e', buf, (uint32_t)n);
            } else if (n == 0 || errno != EINTR) {
                close(*fd);
                *fd = -1;
            }
        }
        if (!exited) {
            pid_t w = waitpid(pid, &status, nfds ? WNOHANG : 0);
            if (w == pid || (w < 0 && errno != EINTR))
                exited = 1;
        }
    }
    if (WIFEXITED(status))
        send_exit(c, WEXITSTATUS(status));
    else if (WIFSIGNALED(status))
        send_exit(c, 128 + WTERMSIG(status));
    else
        send_exit(c, -1);

done:
    if (out[0] >= 0)
        close(out[0]);
    if (out[1] >= 0)
        close(out[1]);
    if (err[0] >= 0)
        close(err[0]);
    if (err[1] >= 0)
        close(err[1]);
    free(buf);
    free_exec_request(&r);
}

static void do_put(struct conn *c)
{
    char *path = recv_string(c);
    uint32_t mode;
    uint64_t size;
    char *buf;
    int fd;

    if (!path || recv_u32(c, &mode) || recv_u64(c, &size)) {
        free(path);
        return;
    }
    fd = open(path, O_WRONLY | O_CREAT | O_TRUNC, (mode_t)(mode & 07777));
    if (fd < 0) {
        send_error(c, path, strerror(errno));
        discard(c, size);
        free(path);
        return;
    }
    /* The umask applies to open() */
    fchmod(fd, (mode_t)(mode & 07777));

    buf = (char *)malloc(CHUNK);
    while (buf && size > 0) {
        size_t n = size > CHUNK ? CHUNK : (size_t)size, done = 0;
        if (recv_all(c, buf, n))
            break;
        while (done < n) {
            ssize_t w = write(fd, buf + done, n - done);
            if (w < 0 && errno == EINTR)
                continue;
            if (w <= 0) {
                send_error(c, path, strerror(errno));
                discard(c, size - n);
                goto failed;
            }
            done += (size_t)w;
        }
        size -= n;
    }
    if (close(fd)) {
        fd = -1;
        send_error(c, path, strerror(errno));
    } else if (size == 0) {
        send_frame(c, 'k', NULL, 0);
    }
    fd = -1;
failed:
    if (fd >= 0)
        close(fd);
    free(buf);
    free(path);
}

static void do_get(struct conn *c)
{
    char *path = recv_string(c);
    unsigned char head[9];
    struct stat st;
    char *buf;
    uint64_t left;
    int fd;

    if (!path)
        return;
    fd = open(path, O_RDONLY);
    if (fd < 0 || fstat(fd, &st)) {
        send_error(c, path, strerror(errno));
        if (fd >= 0)
            close(fd);
        free(path);
        return;
    }
    head[0] = 'd';
    put_u64(head + 1, (uint64_t)st.st_size);
    send_all(c, head, 9);
    buf = (char *)malloc(CHUNK);
    for (left = (uint64_t)st.st_size; buf && left > 0;) {
        ssize_t n = read(fd, buf, left > CHUNK ? CHUNK : (size_t)left);
        if (n < 0 && errno == EINTR)
            continue;
        /* A file that shrank can't be completed; the client sees the
         * connection close early */
        if (n <= 0 || send_all(c, buf, (size_t)n))
            break;
        left -= (uint64_t)n;
    }
    free(buf);
    close(fd);
    free(path);
}

#endif

static void handle(sock_t s)
{
    struct conn c;
    unsigned char op;

    c.s = s;
    c.dead = 0;
    if (send_all(&c, GREETING, sizeof GREETING) == 0 && recv_all(&c, &op, 1) == 0) {
        switch (op) {
        case 'x':
            do_exec(&c);
            break;
        case 'p':
            do_put(&c);
            break;
        case 'g':
            do_get(&c);
            break;
        default:
            send_error(&c, "request", "unknown operation");
        }
    }
    close_socket(s);
}

#ifdef _WIN32
static DWORD WINAPI handle_thread(LPVOID arg)
{
    handle((sock_t)(uintptr_t)arg);
    return 0;
}
#endif

int main(int argc, char **argv)
{
    struct sockaddr_in addr;
    sock_t listener;
    long port = DEFAULT_PORT;

    if (argc > 1) {
        char *end;
        port = strtol(argv[1], &end, 10);
        if (*end || port < 1 || port > 65535) {
            fprintf(stderr, "usage: %s [port]\n", argv[0]);
            return 2;
        }
    }

#ifdef _WIN32
    {
        WSADATA wsa;
        if (WSAStartup(MAKEWORD(2, 2), &wsa)) {
            fprintf(stderr, "goldboot-agent: WSAStartup failed\n");
            return 1;
        }
    }
#else
    signal(SIGPIPE, SIG_IGN);
#endif

    listener = socket(AF_INET, SOCK_STREAM, 0);
    if (listener == INVALID_SOCKET) {
        fprintf(stderr, "goldboot-agent: socket failed\n");
        return 1;
    }
#ifdef _WIN32
    /* Commands mustn't inherit the sockets */
    SetHandleInformation((HANDLE)listener, HANDLE_FLAG_INHERIT, 0);
#else
    {
        int one = 1;
        setsockopt(listener, SOL_SOCKET, SO_REUSEADDR, (const char *)&one, sizeof one);
        fcntl(listener, F_SETFD, FD_CLOEXEC);
    }
#endif
    memset(&addr, 0, sizeof addr);
    addr.sin_family = AF_INET;
    addr.sin_addr.s_addr = htonl(INADDR_ANY);
    addr.sin_port = htons((unsigned short)port);
    if (bind(listener, (struct sockaddr *)&addr, sizeof addr) || listen(listener, 16)) {
        fprintf(stderr, "goldboot-agent: can't listen on port %ld\n", port);
        return 1;
    }
    fprintf(stderr, "goldboot-agent: listening on port %ld\n", port);

    for (;;) {
        sock_t s = accept(listener, NULL, NULL);
        if (s == INVALID_SOCKET)
            continue;
#ifdef _WIN32
        {
            HANDLE thread;
            SetHandleInformation((HANDLE)s, HANDLE_FLAG_INHERIT, 0);
            thread = CreateThread(NULL, 0, handle_thread, (LPVOID)(uintptr_t)s, 0, NULL);
            if (thread)
                CloseHandle(thread);
            else
                handle(s);
        }
#else
        {
            pid_t pid;
            /* Reap the handlers of earlier connections */
            while (waitpid(-1, NULL, WNOHANG) > 0)
                ;
            fcntl(s, F_SETFD, FD_CLOEXEC);
            pid = fork();
            if (pid == 0) {
                close(listener);
                handle(s);
                _exit(0);
            }
            if (pid < 0)
                handle(s);
            else
                close(s);
        }
#endif
    }
}
