#!/usr/bin/env bash
# Select a native Windows Perl for openssl-src when Cargo runs under Git Bash.
set -euo pipefail

case "$(uname -s)" in
  MINGW* | MSYS* | CYGWIN*) ;;
  *) exit 0 ;;
esac

can_build_openssl() {
  "$1" -MLocale::Maketext::Simple -MParams::Check -e 'exit 0' >/dev/null 2>&1
}

write_perl() {
  if [ -n "${GITHUB_ENV:-}" ]; then
    echo "PERL=$1" >> "$GITHUB_ENV"
  else
    echo "PERL=$1"
  fi
}

if [ -n "${PERL:-}" ] && can_build_openssl "$PERL"; then
  perl_path="$PERL"
  if command -v cygpath >/dev/null 2>&1; then
    perl_path="$(cygpath -m "$perl_path")"
  fi
  write_perl "$perl_path"
  echo "Using native Windows Perl: $perl_path"
  exit 0
fi

IFS=':' read -r -a path_dirs <<< "$PATH"
for dir in "${path_dirs[@]}"; do
  case "$dir" in
    "" | /bin | /usr/bin | /usr/local/bin | /mingw32/bin | /mingw64/bin | /ucrt64/bin | /clang64/bin)
      continue
      ;;
  esac
  candidate="$dir/perl.exe"
  if [ -x "$candidate" ] && can_build_openssl "$candidate"; then
    perl_path="$(cygpath -m "$candidate")"
    write_perl "$perl_path"
    echo "Using native Windows Perl: $perl_path"
    exit 0
  fi
done

echo "::error::No native Windows Perl with Locale::Maketext::Simple and Params::Check was found in PATH" >&2
exit 1
