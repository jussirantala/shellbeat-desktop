#!/bin/sh
# check.sh - repository sanity checks.
#
#   tools/check.sh            check all tracked files (git ls-files)
#   tools/check.sh --staged   check only staged files (git diff --cached)
#
# POSIX sh, uses only ash/BusyBox-compatible tools. Prints a FAIL line
# (with the file name) per problem and exits 1 if anything failed, otherwise
# prints "check.sh: all checks passed".
#
# Secret scanning can be turned off per line with a "check:allow-secret" marker.

cd "$(git rev-parse --show-toplevel)" || exit 1

staged=0
for arg in "$@"; do
  [ "$arg" = "--staged" ] && staged=1
done

FAILED=0

fail() {
  # $1 = file, $2 = what went wrong
  echo "FAIL: $1: $2"
  FAILED=$((FAILED + 1))
}

# ---------------------------------------------------------------------------
# File list
# ---------------------------------------------------------------------------
list_file=".check-list.$$"
if [ "$staged" = 1 ]; then
  git diff --cached --name-only --diff-filter=ACMR > "$list_file"
else
  git ls-files > "$list_file"
fi

# ---------------------------------------------------------------------------
# Patterns and helpers
# ---------------------------------------------------------------------------
# A PEM/OpenSSH/RSA/etc. private key block, and typical inline credentials.
# Double quotes let us put both quote characters inside the bracket classes.
BEGIN_KEY='-----BEGIN.*PRIVATE KEY'  # check:allow-secret
CRED="password[[:space:]]*=[[:space:]]*[\"'][^\"']"  # check:allow-secret

is_text() {
  case "$1" in
    *.cpp | *.h | *.qml | *.js | *.sh | *.spec | *.desktop | \
    *.md | *.yml | *.yaml | *.txt | *.ts | CMakeLists.txt | */CMakeLists.txt)
      return 0 ;;
  esac
  return 1
}

is_shell() {
  case "$1" in
    *.sh | .githooks/*)
      return 0 ;;
  esac
  return 1
}

is_yaml() {
  case "$1" in
    *.yml | *.yaml)
      return 0 ;;
  esac
  return 1
}

is_under_3rdparty() {
  case "$1" in
    3rdparty/* | */3rdparty/*)
      return 0 ;;
  esac
  return 1
}

# Detect optional tools once.
HAVE_YAML=0
# Detect with -I so the probe matches the isolated invocation used below.
python3 -I -c 'import yaml' >/dev/null 2>&1 && HAVE_YAML=1

QMLLINT=""
if [ -x /usr/lib64/qt5/bin/qmllint ]; then
  QMLLINT=/usr/lib64/qt5/bin/qmllint
elif command -v qmllint >/dev/null 2>&1; then
  QMLLINT=qmllint
fi

MAX_BYTES=1048576   # 1 MiB
CR=$(printf '\r')

# ---------------------------------------------------------------------------
# Per-file checks
# ---------------------------------------------------------------------------
checked=0
saw_yaml=0
saw_qml=0

while IFS= read -r f; do
  [ -f "$f" ] || continue
  checked=$((checked + 1))

  # a) Secrets: never commit SSH keys or test passwords. Lines carrying the
  #    "check:allow-secret" marker are removed before scanning.
  if sed '/check:allow-secret/d' "$f" 2>/dev/null | grep -qi -e "$BEGIN_KEY" -e "$CRED"; then
    fail "$f" "contains what looks like a private key or a password literal"
  fi

  # b) Size: nothing over 1 MiB outside 3rdparty/.
  if ! is_under_3rdparty "$f"; then
    size=$(wc -c < "$f" 2>/dev/null || echo 0)
    [ "$size" -gt "$MAX_BYTES" ] && fail "$f" "larger than 1 MiB"
  fi

  # c) Clean text files: no CRLF, no trailing whitespace, no conflict markers.
  if is_text "$f"; then
    if grep -q '[[:space:]]$' "$f" 2>/dev/null; then
      # Distinguish a CR (CRLF endings) from ordinary trailing whitespace.
      if grep -q -e "$CR" "$f" 2>/dev/null; then
        fail "$f" "has CRLF line endings"
      else
        fail "$f" "has trailing whitespace"
      fi
    fi
    if grep -q -e '^<<<<<<< ' -e '^>>>>>>> ' "$f" 2>/dev/null; then
      fail "$f" "contains a merge-conflict marker"
    fi
  fi

  # d) Shell scripts must parse.
  if is_shell "$f"; then
    sh -n "$f" 2>/dev/null || fail "$f" "sh -n syntax error"
  fi

  # e) YAML must parse when a parser is available.
  if is_yaml "$f"; then
    saw_yaml=1
    if [ "$HAVE_YAML" = 1 ]; then
      python3 -I -c 'import sys,yaml; yaml.safe_load(open(sys.argv[1]))' "$f" 2>/dev/null \
        || fail "$f" "invalid YAML"
    fi
  fi

  # g) Placeholder: QML lint.
  case "$f" in
    *.qml) saw_qml=1 ;;
  esac
  if [ -n "$QMLLINT" ]; then
    case "$f" in
      *.qml) "$QMLLINT" "$f" >/dev/null 2>&1 || fail "$f" "qmllint reported problems" ;;
    esac
  fi
done < "$list_file"

rm -f "$list_file"

# ---------------------------------------------------------------------------
# SKIP notes for checks whose tool or inputs are missing
# ---------------------------------------------------------------------------
if [ "$saw_yaml" = 1 ] && [ "$HAVE_YAML" = 0 ]; then
  echo "SKIP: YAML parse (python3 yaml module not available)"
fi
if [ "$saw_qml" = 1 ] && [ -z "$QMLLINT" ]; then
  echo "SKIP: qmllint (tool not found)"
fi

# ---------------------------------------------------------------------------
# Result
# ---------------------------------------------------------------------------
if [ "$FAILED" -gt 0 ]; then
  echo "check.sh: $FAILED problem(s) found"
  exit 1
fi
echo "check.sh: all checks passed"
