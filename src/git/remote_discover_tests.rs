//! `discover` against a real temporary git repository and a real hosts.toml:
//! an `ssh.<forge>` remote resolves to `<forge>` only when the config holds a
//! Fjord instance URL for that forge. Each case runs in a child test
//! process because it sets the working directory and `FJ_CONFIG_DIR`.
use super::discover;

const PAT_CONFIG: &str = r#"[hosts."commons.fjord.host"]
git_protocol = "ssh"
"#;

const FJORD_ACCOUNT_CONFIG: &str = r#"[hosts."gateway.example"]
auth_kind = "fjord_account"

[hosts."gateway.example".fjord_account]
platform_url = "https://gateway.example"
default_instance_public_url = "https://commons.fjord.host"
"#;

fn run_in_child(test: &str, case: &str) -> bool {
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test, "--nocapture"])
        .env("FJ_DISCOVER_CASE", case)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{case}: {}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    true
}

/// (config, remote url, --host, expected host)
const CASES: &[(&str, &str, Option<&str>, &str)] = &[
    // Fjord Account: the cached instance URL establishes the forge. Both forms.
    (
        FJORD_ACCOUNT_CONFIG,
        "git@ssh.commons.fjord.host:o/r.git",
        None,
        "commons.fjord.host",
    ),
    (
        FJORD_ACCOUNT_CONFIG,
        "ssh://git@ssh.commons.fjord.host/o/r.git",
        None,
        "commons.fjord.host",
    ),
    // Nothing configured: the remote keeps the identity it names.
    (
        "",
        "git@ssh.commons.fjord.host:o/r.git",
        None,
        "ssh.commons.fjord.host",
    ),
    (
        "",
        "ssh://git@ssh.commons.fjord.host/o/r.git",
        None,
        "ssh.commons.fjord.host",
    ),
    // Only the parent is a configured PAT host: that does not make ssh.<parent>
    // its git endpoint, so the remote keeps its name.
    (
        PAT_CONFIG,
        "git@ssh.commons.fjord.host:o/r.git",
        None,
        "ssh.commons.fjord.host",
    ),
    (
        PAT_CONFIG,
        "ssh://git@ssh.commons.fjord.host/o/r.git",
        None,
        "ssh.commons.fjord.host",
    ),
    // A PAT host with a web URL is not evidence either.
    (
        "[hosts.\"key.example\"]\nweb_url = \"https://commons.fjord.host\"\n",
        "git@ssh.commons.fjord.host:o/r.git",
        None,
        "ssh.commons.fjord.host",
    ),
    // A stale PAT entry for the instance host beside the Fjord gateway: ambiguous.
    (
        "[hosts.\"commons.fjord.host\"]\n[hosts.\"gateway.example\"]\nauth_kind = \"fjord_account\"\n\n[hosts.\"gateway.example\".fjord_account]\nplatform_url = \"https://gateway.example\"\ndefault_instance_public_url = \"https://commons.fjord.host\"\n",
        "ssh://git@ssh.commons.fjord.host/o/r.git",
        None,
        "ssh.commons.fjord.host",
    ),
    // The Fjord Account keyed by the instance host itself: no ambiguity.
    (
        "[hosts.\"commons.fjord.host\"]\nauth_kind = \"fjord_account\"\n\n[hosts.\"commons.fjord.host\".fjord_account]\nplatform_url = \"https://gateway.example\"\ndefault_instance_public_url = \"https://commons.fjord.host\"\n",
        "git@ssh.commons.fjord.host:o/r.git",
        None,
        "commons.fjord.host",
    ),
    // A PAT forge configured as ssh.<name> beside a Fjord instance at <name>.
    (
        "[hosts.\"commons.fjord.host\"]\n[hosts.\"gateway.example\"]\nauth_kind = \"fjord_account\"\n\n[hosts.\"gateway.example\".fjord_account]\nplatform_url = \"https://gateway.example\"\ndefault_instance_public_url = \"https://commons.fjord.host\"\n[hosts.\"ssh.commons.fjord.host\"]\n",
        "git@ssh.commons.fjord.host:o/r.git",
        None,
        "ssh.commons.fjord.host",
    ),
    // A different Fjord instance does not claim another forge's ssh name.
    (
        FJORD_ACCOUNT_CONFIG,
        "git@ssh.other.example:o/r.git",
        None,
        "ssh.other.example",
    ),
    (
        FJORD_ACCOUNT_CONFIG,
        "ssh://git@ssh.other.example/o/r.git",
        None,
        "ssh.other.example",
    ),
    // An explicit --host is not evidence of the ssh relationship.
    (
        "",
        "git@ssh.commons.fjord.host:o/r.git",
        Some("ssh.commons.fjord.host"),
        "ssh.commons.fjord.host",
    ),
];

#[test]
fn discover_resolves_ssh_remotes_only_to_configured_fjord_instances() {
    let Some(case) = std::env::var("FJ_DISCOVER_CASE").ok() else {
        run_in_child(
            "git::remote::discover_tests::discover_resolves_ssh_remotes_only_to_configured_fjord_instances",
            "all",
        );
        return;
    };
    assert_eq!(case, "all");
    for (config, remote, host, expected) in CASES {
        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("cfg");
        std::fs::create_dir_all(&cfg).unwrap();
        std::fs::write(cfg.join("hosts.toml"), config).unwrap();
        std::env::set_var("FJ_CONFIG_DIR", &cfg);
        std::env::set_var("FJ_NO_KEYCHAIN", "1");
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        for args in [vec!["init", "-q"], vec!["remote", "add", "origin", remote]] {
            let ok = crate::git::command()
                .arg("-C")
                .arg(&repo)
                .args(&args)
                .status()
                .unwrap()
                .success();
            assert!(ok, "git {args:?}");
        }
        std::env::set_current_dir(&repo).unwrap();
        let found = discover(*host).unwrap();
        assert_eq!(&found.host, expected, "{remote} with config {config:?}");
        assert_eq!(found.slug(), "o/r");
    }
}
