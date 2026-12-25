#!/bin/bash
# Build packages from the AUR (https://aur.archlinux.org), along with whatever
# they need from there, and install them. Run as root in the system they're
# for, with the names of the packages.
#
# What's only needed to build them is removed again. If GB_AUR_OUT is set, the
# built packages that are left installed are also copied to that directory.
set -euo pipefail

AUR=https://aur.archlinux.org
BUILD=/var/tmp/goldboot-aur
BUILDER=goldboot-aur

fail() {
	echo "AUR: $*" >&2
	exit 1
}

# A cache of our own, so the downloads can be deleted afterwards
pacman() {
	command pacman --noconfirm --noprogressbar --cachedir "$BUILD/cache" \
		--cachedir /var/cache/pacman/pkg "$@"
}

# makepkg refuses to run as root
as_builder() {
	runuser -u "$BUILDER" -- env HOME="$BUILD" MAKEFLAGS="-j$(nproc)" "$@"
}

# The values of a field in the .SRCINFO of the current directory: those of the
# whole pkgbase and of the given package, for any or this architecture
srcinfo() {
	awk -v field="$1" -v package="$2" -v arch="$(uname -m)" '
		$1 == "pkgbase" { wanted = 1 }
		$1 == "pkgname" { wanted = ($3 == package) }
		wanted && $2 == "=" && ($1 == field || $1 == field "_" arch) { print $3 }
	' .SRCINFO
}

# Build and install a package. The rest of the arguments go to pacman.
install_aur() {
	local name=$1 base dep file files=() siblings=() missing=() from_repos=()
	shift

	case " ${building:-} " in
	*" $name "*) fail "$name depends on itself:$building $name" ;;
	esac
	local building="${building:-} $name"

	# A package's repository is named after its pkgbase
	base=$(curl -fsS --retry 5 "$AUR/rpc/v5/info" -G --data-urlencode "arg[]=$name" |
		sed -nE 's/.*"PackageBase":"([^"]+)".*/\1/p')
	[ -n "$base" ] || fail "there's no package named '$name' (while installing:$building);" \
		"if others provide it, list one of them first"

	if [ ! -d "$BUILD/$base" ]; then
		as_builder git clone --quiet --depth 1 "$AUR/$base.git" "$BUILD/$base"
	fi
	cd "$BUILD/$base"

	mapfile -t missing < <(
		{
			srcinfo depends "$name"
			srcinfo makedepends "$name"
		} | sort -u | xargs -r pacman -T || true
	)
	for dep in "${missing[@]}"; do
		if awk '$1 == "pkgname" { print $3 }' .SRCINFO | grep -qxF -- "${dep%%[<>=]*}"; then
			# Built along with this one
			siblings+=("${dep%%[<>=]*}")
		elif pacman -Sp -- "$dep" >/dev/null 2>&1; then
			from_repos+=("$dep")
		else
			(install_aur "${dep%%[<>=]*}" --asdeps)
		fi
	done
	if [ ${#from_repos[@]} -gt 0 ]; then
		pacman -S --needed --asdeps -- "${from_repos[@]}"
	fi

	# The keys the sources are signed with
	for key in $(srcinfo validpgpkeys "$name"); do
		if [ -e "keys/pgp/$key.asc" ]; then
			as_builder gpg --batch --quiet --import "keys/pgp/$key.asc"
		else
			as_builder gpg --batch --quiet --keyserver hkps://keyserver.ubuntu.com --recv-keys "$key"
		fi
	done

	# Does nothing if another package of this pkgbase already had it built
	as_builder makepkg --nocheck --noconfirm --needed 2>&1 || [ $? -eq 13 ] ||
		fail "$name failed to build"

	for package in "$name" "${siblings[@]}"; do
		file=$(as_builder makepkg --packagelist | while read -r path; do
			built=${path##*/}
			# Drop the version, release, and architecture
			[ "${built%-*-*-*}" != "$package" ] || echo "$path"
		done)
		[ -e "$file" ] || fail "building $base didn't make a package named '$package'"
		files+=("$file")
	done
	pacman -U "$@" -- "${files[@]}"
	if [ ${#siblings[@]} -gt 0 ]; then
		command pacman -D --asdeps -- "${siblings[@]}"
	fi
	printf '%s\n' "${files[@]}" >>"$BUILD/files"
}

installed_before=$(command pacman -Qq)

useradd --system --create-home --home-dir "$BUILD" --shell /usr/bin/nologin "$BUILDER"
# pacman downloads as a user of its own
chmod 755 "$BUILD"
mkdir "$BUILD/cache"
touch "$BUILD/files"
# The system can be from a checkpoint that's older than the mirrors' packages
pacman -Syu
pacman -S --needed --asdeps -- base-devel git

for name in "$@"; do
	# It may have been installed as a dependency of one before it
	if command pacman -Qq -- "$name" >/dev/null 2>&1; then
		command pacman -D --asexplicit -- "$name"
	else
		(install_aur "$name" --asexplicit)
	fi
done

# Remove what was only needed for building, but nothing that was there before
while
	mapfile -t unneeded < <(
		{ command pacman -Qdttq || true; } | grep -vxF -- "$installed_before" || true
	)
	[ ${#unneeded[@]} -gt 0 ]
do
	pacman -Rns -- "${unneeded[@]}"
done

if [ -n "${GB_AUR_OUT:-}" ]; then
	mkdir -p "$GB_AUR_OUT"
	while read -r file; do
		name=${file##*/}
		if command pacman -Qq -- "${name%-*-*-*}" >/dev/null 2>&1; then
			cp "$file" "$GB_AUR_OUT/"
		fi
	done <"$BUILD/files"
fi

# gpg leaves an agent behind, which can take a moment to exit
pkill -u "$BUILDER" || true
cd /
userdel --force "$BUILDER"
rm -rf "$BUILD"
