#!/bin/sh
# Builds the files of a release from the current commit: an archive with the program, the units for
# systemd, the documentation and the licenses, and the file SHA256SUMS. Publishes nothing.
#
#   scripts/build-release.sh          builds the files
#   scripts/build-release.sh --test   also runs `cargo test` with this program
#   scripts/build-release.sh --draft  the same as without an argument, for a commit that is not ready
#                                     to be released: its files say that there is no release yet
#
# The results are in .tmp/release/<version>/. docs/releasing.md has the other steps of a release.
#
# The working tree must have no changes, so that the archive has the content of the commit. The same
# commit and the same tools always result in the same files, also in another directory. The archive
# says which tools these were, in BUILD-INFO. No path of this host is in the program.
#
# Needs git, python3, diff, a C compiler and Rust, whose version is in rust-toolchain.toml. `--test` also
# needs what `cargo test` needs.
set -eu
unset CDPATH
export LC_ALL=C TZ=UTC
umask 022

fail() {
    echo "error: $*" >&2
    exit 1
}

test=
draft=
case "$*" in
'') ;;
--test) test=yes ;;
--draft) draft=yes ;;
'--draft --test' | '--test --draft') test=yes draft=yes ;;
*) fail "the only arguments can be --test and --draft" ;;
esac
root=$(cd "$(dirname "$0")/.." && pwd)
cd "$root"
for tool in git python3 cc cargo rustc diff tar gzip sha256sum objdump; do
    command -v "$tool" >/dev/null || fail "there is no $tool"
done
[ "$(uname -m)" = x86_64 ] || fail "this only works on x86-64"
no_changes() {
    [ -z "$(git status --porcelain --untracked-files=normal)" ] ||
        fail "there are changes that are not in a commit"
}
no_changes
version=$(sed -n '/^\[workspace.package\]/,/^\[/s/^version = "\(.*\)"$/\1/p' Cargo.toml)
[ -n "$version" ] || fail "there is no version in Cargo.toml"
grep -q "^## $version\b" CHANGELOG.md || fail "CHANGELOG.md has no section for $version"
if grep -q "^## $version (not released yet)" CHANGELOG.md || grep -q "There is no release yet" README.md; then
    [ -n "$draft" ] || fail "README.md or CHANGELOG.md says that $version is not released yet.
Correct this first, see docs/releasing.md. To try this script, use --draft"
    echo "This is only a draft: README.md or CHANGELOG.md says that $version is not released yet"
elif [ -n "$draft" ]; then
    fail "README.md and CHANGELOG.md say that $version is released, so this is not a draft"
fi
# Later versions must be able to restore the VMs that this one saves. Their tests need these files.
formats=crates/tivisor/tests/saved_formats
[ -n "$draft" ] || diff -r "$formats/current" "$formats/$version" >&2 ||
    fail "$formats/$version is not a copy of $formats/current, see docs/releasing.md"
# Nobody may change or remove the files of an earlier release whose VMs this one must restore.
series() {
    echo "$1" | cut -d . -f 2
}
# Without release candidates, whose VMs no version has to restore.
earlier=$(git tag --list 'v0.*' | sed -n 's/^v\(0\.[0-9]*\.[0-9]*\)$/\1/p' | grep -Fxv "$version" || true)
if [ -z "$draft" ] && [ "${version%%-*}" != 0.1.0 ]; then
    before=$(($(series "$version") - 1))
    # The first series has none before it.
    [ "$before" -gt 0 ] || before=1
    echo "$earlier" | grep -q "^0\.$before\." ||
        fail "there is no tag of a release 0.$before, so its files would not be compared. Run git fetch --tags"
fi
for release in $([ -n "$draft" ] || { echo "$earlier" && ls "$formats"; } | sort -u); do
    case $release in
    current | "$version") continue ;;
    esac
    if [ ! -d "$formats/$release" ]; then
        [ "$(series "$release")" -lt "$(($(series "$version") - 1))" ] ||
            [ "$(series "$release")" -gt "$(series "$version")" ] ||
            fail "$formats/$release is missing, but this version must restore what $release has saved"
    else
        git rev-parse --quiet --verify "refs/tags/v$release" >/dev/null ||
            fail "there is no tag v$release for $formats/$release. If it exists, run git fetch --tags"
        git diff --quiet "refs/tags/v$release" HEAD -- "$formats/$release" ||
            fail "$formats/$release is not as in the release $release. Undo the change"
    fi
done
commit=$(git rev-parse HEAD)
time=$(git log -1 --format=%ct)

# Without the paths of this host. The separator allows spaces in them. This replaces RUSTFLAGS and
# the flags in the settings of cargo.
separator=$(printf '\037')
CARGO_ENCODED_RUSTFLAGS="--remap-path-prefix=${CARGO_HOME:-$HOME/.cargo}=/cargo"
CARGO_ENCODED_RUSTFLAGS="$CARGO_ENCODED_RUSTFLAGS$separator--remap-path-prefix=$root=/tivisor"
export CARGO_ENCODED_RUSTFLAGS CARGO_INCREMENTAL=0
unset RUSTFLAGS
export CARGO_TARGET_DIR="$root/target/release-files"
# Not from the settings of cargo, because the program would then be in another directory.
target=x86_64-unknown-linux-gnu
program=$CARGO_TARGET_DIR/$target/release/tivisor

rm -f "$program"
cargo build --release --locked --target "$target" -p tivisor
[ "$("$program" --version)" = "tivisor $version" ] || fail "the program has another version"
for path in "$root" "$HOME"; do
    ! grep -aqF "$path" "$program" || fail "the program contains the path $path"
done
sum=$(sha256sum <"$program")

if [ -n "$test" ]; then
    cargo test --release --locked --target "$target" -p tivisor -p tivisor-common \
        -p tivisor-launch -p tivisor-variables
    # The tests must have used the program that is in the archive.
    [ "$(sha256sum <"$program")" = "$sum" ] || fail "the tests have built another program"
fi

name=tivisor-$version${draft:+-draft}-x86_64-linux-gnu
result=$root/.tmp/release/$version${draft:+-draft}
mkdir -p "$root/.tmp"
work=$(mktemp -d "$root/.tmp/build-release.XXXXXX")
trap 'rm -rf "$work"' EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
files=$work/$name
mkdir "$files" "$files/bin"
git archive --output "$work/source.tar" "$commit" README.md CHANGELOG.md SECURITY.md LICENSE NOTICE \
    docs/spec ':(glob)docs/*.md' examples scripts/build-firmware.sh scripts/try-ubuntu.sh
tar -x -C "$files" -f "$work/source.tar"
cp "$program" "$files/bin/tivisor"

# The program contains the crates and the standard library of Rust. Their licenses require their
# texts in the archive.
cp "$(rustc --print sysroot)/share/doc/rust/COPYRIGHT-library.html" "$work/rust.html" ||
    fail "this installation of Rust has no licenses of the standard library"
cargo metadata --format-version 1 --locked --filter-platform "$target" |
    python3 -I "$root/scripts/collect-licenses.py" "$files/licenses"
mv "$work/rust.html" "$files/licenses/rust-standard-library.html"

glibc=$(objdump -T "$program" | grep -o 'GLIBC_[0-9.]*' | cut -d _ -f 2 | sort -Vu | tail -n 1)
cat >"$files/BUILD-INFO" <<END_OF_INFO
version: $version
commit: $commit
rustc: $(rustc --version)
cc: $(cc --version | head -n 1)
needs: glibc ${glibc:?} or newer, libgcc_s.so.1
END_OF_INFO

chmod -R u=rwX,go=rX "$files"
tar -C "$work" --sort=name --format=ustar --mtime="@$time" --owner=0 --group=0 --numeric-owner \
    -cf "$work/$name.tar" "$name"
gzip -9 --no-name "$work/$name.tar"
(cd "$work" && sha256sum "$name.tar.gz" >SHA256SUMS)
# Somebody can have changed the source since the start, which took long with --test.
no_changes
[ "$(git rev-parse HEAD)" = "$commit" ] || fail "there is another commit now"
mkdir -p "$result"
mv "$work/$name.tar.gz" "$work/SHA256SUMS" "$result/"
echo "The files are in $result:"
cat "$result/SHA256SUMS"
