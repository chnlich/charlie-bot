//! `dev/install-cargo-nextest.sh` against a stand-in curl, with no network access and an empty CARGO_HOME in a
//! temporary directory. The stand-in answers the public release address with the recorded 403, the API's release
//! endpoint with a release JSON that names the asset, the asset endpoint with a redirect to a signed address, and
//! the signed address with a fixture tarball. The three cases are the recorded failure's shape: with GH_TOKEN the
//! install goes through the API way and exits 0, without GH_TOKEN it exits with the curl error, and an API answer
//! of other bytes fails the checksum before anything unpacks. Each test launches the script, so each is an
//! integration test.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use charliebot_shell_harness::{self as harness, Env, Run, Sandbox, write_executable};
use sha2::{Digest, Sha256};

const TOKEN: &str = "fixture-token";
const SIGNED_URL: &str = "https://release-assets.githubusercontent.com/fixture-signed-asset";

/// The curl stand-in. It logs each call's URL and the token it carried to FAKE_CURL_LOG, answers the public
/// release address with the recorded 403, the release endpoint with a JSON whose asset names this host's
/// architecture, the asset endpoint with a redirect to SIGNED_URL, and the signed address with FAKE_TARBALL.
const CURL_STUB: &str = r#"set -u
out=''
write_format=''
config=''
url=''
while (($#)); do
  case "$1" in
    -o) out=$2; shift 2 ;;
    -w) write_format=$2; shift 2 ;;
    -K) config=$2; shift 2 ;;
    -H) shift 2 ;;
    --proto|--retry) shift 2 ;;
    -*) shift ;;
    *) url=$1; shift ;;
  esac
done

auth=''
if [[ $config == - ]]; then
  cfg=$(cat)
  auth=${cfg##*Bearer }
  auth=${auth%%\"*}
fi
printf '%s\t%s\n' "$url" "${auth:-none}" >> "${FAKE_CURL_LOG:?}"

case "$url" in
  https://github.com/nextest-rs/nextest/releases/download/*)
    echo 'curl: (22) The requested URL returned error: 403' >&2
    exit 22
    ;;
  https://api.github.com/repos/nextest-rs/nextest/releases/tags/*)
    tag=${url##*/tags/}
    version=${tag#cargo-nextest-}
    arch=$(uname -m)
    body=$(printf '{"assets":[{"url":"https://api.github.com/repos/nextest-rs/nextest/releases/assets/777001","id":777001,"node_id":"RA_fixture","name":"cargo-nextest-%s-%s-unknown-linux-gnu.tar.gz","label":"","uploader":{"login":"fixture"},"browser_download_url":"https://github.com/fixture"}]}' "$version" "$arch")
    if [[ -n $out ]]; then printf '%s' "$body" >"$out"; else printf '%s' "$body"; fi
    ;;
  https://api.github.com/repos/nextest-rs/nextest/releases/assets/*)
    if [[ -n $out ]]; then : >"$out"; fi
    if [[ $write_format == *redirect_url* ]]; then
      printf '%s' 'https://release-assets.githubusercontent.com/fixture-signed-asset'
    fi
    ;;
  https://release-assets.githubusercontent.com/*)
    if [[ -n $out ]]; then cat "$FAKE_TARBALL" >"$out"; else cat "$FAKE_TARBALL"; fi
    ;;
  *)
    echo "stub curl: unexpected url: $url" >&2
    exit 3
    ;;
esac
"#;

/// The cargo stand-in: `cargo nextest ...` runs the installed `cargo-nextest` with the same arguments, as cargo
/// does for an external subcommand.
const CARGO_STUB: &str = r#"if [[ "${1:-}" == nextest ]]; then
  exec cargo-nextest "$@"
fi
echo "stub cargo: unsupported arguments: $*" >&2
exit 1
"#;

/// The sha256sum stand-in for `sha256sum --check --status`: the fixture tarball cannot match the release's pinned
/// digest, so the check compares the file's real digest, from FAKE_SHA256SUM, with FAKE_ARCHIVE_SHA.
const SHA256SUM_STUB: &str = r#"set -u
line=$(cat)
file=${line##* }
digest=$("$FAKE_SHA256SUM" -- "$file")
digest=${digest%% *}
if [[ $digest == "$FAKE_ARCHIVE_SHA" ]]; then
  exit 0
fi
echo "checksum mismatch for $file" >&2
exit 1
"#;

/// sha256sum on the PATH the test process started with, for the checksum stand-in to call by absolute path.
fn host_sha256sum() -> PathBuf {
  env::var_os("PATH")
    .and_then(|path| {
      env::split_paths(&path).map(|dir| dir.join("sha256sum")).find(|candidate| candidate.is_file())
    })
    .expect("sha256sum on PATH")
}

/// The VERSION the installer pins, so the fixture's version answer matches it.
fn pinned_version() -> String {
  let script = fs::read_to_string(harness::repo_root().join("dev/install-cargo-nextest.sh"))
    .expect("read the installer");
  script
    .lines()
    .find_map(|line| line.strip_prefix("VERSION=\"").and_then(|rest| rest.strip_suffix('"')))
    .expect("the installer pins a VERSION")
    .to_string()
}

/// A tarball holding a `cargo-nextest` that answers `nextest --version` with the pinned version, and its sha256.
fn nextest_tarball(sandbox: &Sandbox, version: &str) -> (PathBuf, String) {
  let package = sandbox.dir("package");
  write_executable(
    &package.join("cargo-nextest"),
    format!(
      "#!/usr/bin/env bash\nif [[ \"${{1:-}}\" == nextest && \"${{2:-}}\" == --version ]]; then\n  printf 'cargo-nextest %s (fixture)\\n' '{version}'\n  exit 0\nfi\nexit 1\n"
    ),
  );
  let tarball = sandbox.root().join("nextest.tar.gz");
  let mut command = harness::command("tar", &sandbox.env());
  command.arg("-czf").arg(&tarball).arg("-C").arg(&package).arg(".");
  let run = harness::run(&mut command);
  assert_eq!(run.code, 0, "{}", run.describe());
  let digest = Sha256::digest(fs::read(&tarball).expect("read the tarball"));
  let sha = digest.iter().map(|byte| format!("{byte:02x}")).collect();
  (tarball, sha)
}

/// The environment of one installer run: an empty CARGO_HOME, the stand-ins' fixtures, and no GH_TOKEN unless
/// the case adds one.
fn installer_env(sandbox: &Sandbox, cargo_home: &Path, tarball: &Path, archive_sha: &str) -> Env {
  let mut env = sandbox.env();
  env.remove("GH_TOKEN");
  env.insert("CARGO_HOME".to_string(), cargo_home.display().to_string());
  env.insert("FAKE_CURL_LOG".to_string(), sandbox.root().join("curl.log").display().to_string());
  env.insert("FAKE_TARBALL".to_string(), tarball.display().to_string());
  env.insert("FAKE_SHA256SUM".to_string(), host_sha256sum().display().to_string());
  env.insert("FAKE_ARCHIVE_SHA".to_string(), archive_sha.to_string());
  env
}

fn run_installer(env: &Env) -> Run {
  let mut command = harness::command("bash", env);
  command.arg(harness::repo_root().join("dev/install-cargo-nextest.sh"));
  harness::run(&mut command)
}

/// The stand-in's log as (url, token) pairs.
fn curl_log(sandbox: &Sandbox) -> Vec<(String, String)> {
  let path = sandbox.root().join("curl.log");
  fs::read_to_string(&path)
    .unwrap_or_default()
    .lines()
    .map(|line| {
      let (url, auth) = line.split_once('\t').expect("a log line is url<TAB>token");
      (url.to_string(), auth.to_string())
    })
    .collect()
}

/// A sandbox with the three stand-ins installed and the served bytes chosen; returns the run environment and the
/// empty CARGO_HOME.
struct Fixture {
  env: Env,
  cargo_home: PathBuf,
}

fn make_fixture(sandbox: &Sandbox, served: &Path, archive_sha: &str) -> Fixture {
  sandbox.stub("curl", CURL_STUB);
  sandbox.stub("cargo", CARGO_STUB);
  sandbox.stub("sha256sum", SHA256SUM_STUB);
  let cargo_home = sandbox.dir("cargo-home");
  Fixture { env: installer_env(sandbox, &cargo_home, served, archive_sha), cargo_home }
}

#[test]
#[ignore = "integration"]
fn a_refused_release_download_installs_through_the_api_with_the_token() {
  let sandbox = Sandbox::new();
  let version = pinned_version();
  let (tarball, archive_sha) = nextest_tarball(&sandbox, &version);
  let mut fixture = make_fixture(&sandbox, &tarball, &archive_sha);
  fixture.env.insert("GH_TOKEN".to_string(), TOKEN.to_string());

  let run = run_installer(&fixture.env);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(
    run.stderr.contains("the public release download failed; trying the GitHub API"),
    "{}",
    run.stderr
  );
  assert!(run.stdout.contains(&format!("cargo-nextest {version}")), "{}", run.stdout);
  assert!(fixture.cargo_home.join("bin/cargo-nextest").is_file(), "the archive unpacked");

  let calls = curl_log(&sandbox);
  let public = calls.iter().any(|(url, auth)| {
    url.starts_with("https://github.com/nextest-rs/nextest/releases/download/") && auth == "none"
  });
  assert!(public, "the public address was tried without a token: {calls:?}");
  for path in ["releases/tags/", "releases/assets/"] {
    assert!(
      calls.iter().any(|(url, auth)| {
        url.starts_with("https://api.github.com/repos/nextest-rs/nextest/")
          && url.contains(path)
          && auth == TOKEN
      }),
      "no {path} call carried the token: {calls:?}"
    );
  }
  assert!(
    calls.iter().any(|(url, auth)| url == SIGNED_URL && auth == "none"),
    "the signed address was fetched without a token: {calls:?}"
  );
  for (url, auth) in &calls {
    if auth == TOKEN {
      assert!(url.starts_with("https://api.github.com/"), "the token reached {url}");
    }
  }
}

#[test]
#[ignore = "integration"]
fn a_refused_release_download_without_a_token_fails_with_the_curl_error() {
  let sandbox = Sandbox::new();
  let version = pinned_version();
  let (tarball, archive_sha) = nextest_tarball(&sandbox, &version);
  let fixture = make_fixture(&sandbox, &tarball, &archive_sha);

  let run = run_installer(&fixture.env);

  assert_eq!(run.code, 22, "{}", run.describe());
  assert!(run.stderr.contains("curl: (22)"), "{}", run.stderr);
  assert!(run.stderr.contains("403"), "{}", run.stderr);
  assert!(!fixture.cargo_home.join("bin/cargo-nextest").exists(), "nothing was installed");
  let calls = curl_log(&sandbox);
  assert!(
    calls.iter().all(|(url, _)| url.starts_with("https://github.com/")),
    "the API was tried without a token: {calls:?}"
  );
}

#[test]
#[ignore = "integration"]
fn an_api_answer_of_other_bytes_fails_the_checksum_and_unpacks_nothing() {
  let sandbox = Sandbox::new();
  let version = pinned_version();
  let (_tarball, archive_sha) = nextest_tarball(&sandbox, &version);
  let wrong = sandbox.root().join("wrong-answer.bin");
  fs::write(&wrong, b"other bytes\n").expect("write the wrong answer");
  let mut fixture = make_fixture(&sandbox, &wrong, &archive_sha);
  fixture.env.insert("GH_TOKEN".to_string(), TOKEN.to_string());

  let run = run_installer(&fixture.env);

  assert_ne!(run.code, 0, "{}", run.describe());
  assert!(!fixture.cargo_home.join("bin/cargo-nextest").exists(), "nothing was unpacked");
  let unpacked = fs::read_dir(fixture.cargo_home.join("bin")).map_or(0, |entries| entries.count());
  assert_eq!(unpacked, 0, "the bin directory holds an unpacked file");
  let calls = curl_log(&sandbox);
  assert!(
    calls.iter().any(|(url, _)| url.contains("releases/assets/")),
    "the API way was not tried: {calls:?}"
  );
}
