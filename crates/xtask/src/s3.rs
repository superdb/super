//! The S3 server for script tests that use Go's `testdata/s3.sh`.
//!
//! Go wires those tests up with no help from its runner: `make test-system`
//! puts Go's `bin` directory, where `make bin/rustfs` unpacks rustfs, on
//! `ZTEST_PATH`, and each test's `s3.sh` starts rustfs on a free port and
//! exports the `AWS_*` variables for its clients (`super` and the `aws`
//! CLI, which GitHub's runners have).
//!
//! This runner does the same, with two differences.  It finds rustfs
//! where `superdb_testutil::rustfs::find` looks (`$RUSTFS`, `PATH`,
//! `bin/rustfs` from `make bin/rustfs`), and when there is none it reports those tests as
//! unavailable rather than failing them, so machines without rustfs (CI
//! today, a Mac) still pass.  And it puts a directory of stand-ins first
//! on those tests' `PATH`:
//!
//! * `rustfs`, which runs the real one bound to 127.0.0.1 rather than
//!   `localhost`, and without its web console (which would listen on all
//!   interfaces at the fixed port 9001, so parallel tests would collide).
//! * `aws`, if there is no aws CLI: the two commands the tests use,
//!   `aws s3api create-bucket --bucket B` and `aws s3 cp [--quiet] FILE
//!   s3://B[/KEY]`, done with curl, which signs S3 requests itself.  Like
//!   the aws CLI, it retries a 503, which rustfs answers while it starts.

use std::path::Path;

use crate::cleanup::TempDir;

/// The stand-ins' directory, which lives as long as this does.
pub struct Tools {
    dir: TempDir,
}

impl Tools {
    /// Makes the stand-ins for the rustfs at `rustfs`.
    pub fn new(rustfs: &Path) -> Result<Tools, String> {
        let dir = TempDir::new("ztest-s3").map_err(|e| e.to_string())?;
        let rustfs = rustfs
            .canonicalize()
            .map_err(|e| format!("{}: {e}", rustfs.display()))?;
        write_script(&dir.path().join("rustfs"), &rustfs_script(&rustfs))?;
        if !on_path("aws") {
            write_script(&dir.path().join("aws"), AWS_SCRIPT)?;
        }
        Ok(Tools { dir })
    }

    /// The directory to put first on `PATH`.
    pub fn path(&self) -> String {
        self.dir.path().display().to_string()
    }
}

/// Whether a test needs the S3 server: it sources Go's `s3.sh`.
pub fn needs_s3(z: &crate::ztest::ZTest) -> bool {
    z.inputs.iter().flatten().any(|f| f.name == "s3.sh")
}

/// Why tests that need S3 can't run without rustfs.
pub const UNAVAILABLE: &str = "needs rustfs (run `make bin/rustfs` in Go's tree, or set RUSTFS)";

fn on_path(name: &str) -> bool {
    std::env::var_os("PATH")
        .is_some_and(|p| std::env::split_paths(&p).any(|d| d.join(name).is_file()))
}

fn write_script(path: &Path, text: &str) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(path, text).map_err(|e| format!("{}: {e}", path.display()))?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
        .map_err(|e| format!("{}: {e}", path.display()))
}

fn rustfs_script(rustfs: &Path) -> String {
    let quoted = rustfs.display().to_string().replace('\'', r"'\''");
    format!(
        r#"#!/bin/bash
# Runs rustfs as Go's testdata/s3.sh asks, but bound to 127.0.0.1 rather
# than localhost, and without its web console.
args=()
for a in "$@"; do
  case $a in
    localhost:*) a=127.0.0.1:${{a#localhost:}} ;;
  esac
  args+=("$a")
done
export RUSTFS_CONSOLE_ENABLE=false
exec '{quoted}' "${{args[@]}}"
"#
    )
}

const AWS_SCRIPT: &str = r#"#!/bin/bash
# A stand-in for the two aws CLI commands Go's S3 ztests run, with curl.
set -e
usage() { echo "aws stand-in: unsupported: $*" >&2; exit 2; }
endpoint=${AWS_ENDPOINT_URL_S3:?}
sign=(--aws-sigv4 "aws:amz:${AWS_REGION:-us-east-1}:s3" --user "$AWS_ACCESS_KEY_ID:$AWS_SECRET_ACCESS_KEY")
# Sends a request, retrying a 503 (rustfs starting) as the aws CLI does.
request() {
  local out code delay=0.05
  out=$(mktemp)
  for _ in 1 2 3 4 5 6 7 8 9 10; do
    code=$(curl -sS -o "$out" -w '%{http_code}' "${sign[@]}" "$@") || code=000
    [ "$code" = 503 ] || [ "$code" = 000 ] || break
    sleep $delay
    delay=$(awk "BEGIN {print $delay * 2}")
  done
  if [ "${code:0:1}" != 2 ]; then
    cat "$out" >&2
    echo >&2
    rm -f "$out"
    echo "aws stand-in: HTTP $code" >&2
    exit 1
  fi
  rm -f "$out"
}
case "$1 $2" in
  "s3api create-bucket")
    shift 2
    [ "$1" = --bucket ] && [ -n "$2" ] || usage "$@"
    request -X PUT "$endpoint/$2"
    ;;
  "s3 cp")
    shift 2
    [ "$1" = --quiet ] && shift
    src=$1 dst=$2
    case $dst in
      s3://*) ;;
      *) usage cp "$@" ;;
    esac
    dst=${dst#s3://}
    case $dst in
      */*) [ -n "${dst#*/}" ] || dst=$dst${src##*/} ;;
      *) dst=$dst/${src##*/} ;;
    esac
    request -T "$src" "$endpoint/$dst"
    ;;
  *) usage "$@" ;;
esac
"#;
