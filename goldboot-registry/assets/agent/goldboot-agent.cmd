@echo off
rem Starts goldboot-agent at the first logon of a Windows build. The port and
rem the ready marker must match AGENT_PORT and WINDOWS_AGENT_READY in
rem goldboot-registry/src/builder/qemu.rs.
set arch=%PROCESSOR_ARCHITECTURE%
if defined PROCESSOR_ARCHITEW6432 set arch=%PROCESSOR_ARCHITEW6432%
if /i "%arch%"=="AMD64" set arch=amd64
if /i "%arch%"=="ARM64" set arch=arm64
if /i "%arch%"=="x86" set arch=i386
netsh advfirewall firewall add rule name=goldboot dir=in action=allow protocol=TCP localport=2222
rem Windows XP and Server 2003 only have the firewall command it replaced
if errorlevel 1 netsh firewall add portopening TCP 2222 goldboot
start "goldboot" "%~dp0agent-windows-%arch%.exe" 2222
echo goldboot: agent ready> COM1
