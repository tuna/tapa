#!/bin/sh
set -eu

installer="$TEST_SRCDIR/$TEST_WORKSPACE/install.sh"
cd "$TEST_TMPDIR"
umask 022
prefix="installed release"
mkdir -p "$prefix/usr/bin" package/usr/bin package/usr/share/tapa
printf 'old\n' > "$prefix/usr/bin/tapa"
printf 'new\n' > package/usr/bin/tapa
chmod 755 "$prefix/usr/bin/tapa"

install_package() {
  TAPA_LOCAL_PACKAGE="$1" "$installer" -qq --no-modify-path --no-create-symlinks --target "$prefix/"
}

tar -czf nonexecutable.tar.gz -C package usr
chmod 755 package/usr/bin/tapa
tar -czf incomplete.tar.gz -C package usr/bin
tar -czf profile.tar.gz -C package usr
tar -czf "$prefix/release.tar.gz" -C package usr
head -c -8 "$prefix/release.tar.gz" > damaged.tar.gz
for archive in missing.tar.gz nonexecutable.tar.gz incomplete.tar.gz damaged.tar.gz; do
  if install_package "$archive"; then
    echo "Unexpected successful installation of $archive" >&2
    exit 1
  fi
  test "$(cat "$prefix/usr/bin/tapa")" = old
done

install_package "$prefix/release.tar.gz"
test "$(cat "$prefix/usr/bin/tapa")" = new
test -x "$prefix/usr/bin/tapa"
test "$(stat -c %a "$prefix")" = 755
test ! -e "$prefix/release.tar.gz"

# Profile entries must preserve a custom target literally when the shell reads
# them, rather than expanding metacharacters from the path.
profile_home="$TEST_TMPDIR/profile-home"
literal_prefix="$TEST_TMPDIR/installed '\$PATH"
mkdir "$profile_home"
: > "$profile_home/.profile"
HOME="$profile_home" TAPA_LOCAL_PACKAGE="$TEST_TMPDIR/profile.tar.gz" \
  "$installer" -qq --no-create-symlinks --target "$literal_prefix"
actual=$(HOME="$profile_home" PATH=/usr/bin:/bin sh -c \
  '. "$HOME/.profile"; printf "%s\n%s" "$TAPA_HOME" "$PATH"')
expected=$(printf '%s\n/usr/bin:/bin:%s/usr/bin' "$literal_prefix" "$literal_prefix")
test "$actual" = "$expected"
