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
