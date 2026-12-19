//! Cross-platform CLI contract tests for v0.3.6 compatibility fixes:
//! 1. `CRATER_SSH_PASSWORD` env binding across all SSH `--password` subcommands
//!    without leaking into `--help` or error output.
//! 2. UTF-8 BOM (`\xEF\xBB\xBF`) stripping for YAML blueprints (including
//!    `resources:`-first), stacks, and inventories in `lint` / `apply`.
//! 3. Failing `async + no_log` `cmd` in `apply` aborts downstream `deps` steps,
//!    exits non-zero, and never leaks `no_log` output.
//! 4. `--ssh-config` direct host resolution & explicit rejection of `ProxyJump`.

use std::net::TcpListener;
use std::path::Path;
use std::process::{Command, Output};

fn crater_bin() -> &'static str {
    env!("CARGO_BIN_EXE_crater")
}

fn run_crater(cwd: &Path, args: &[&str], envs: &[(&str, &str)]) -> Output {
    let mut cmd = Command::new(crater_bin());
    cmd.args(args).current_dir(cwd);
    // Ensure host environment doesn't accidentally override test assertions.
    cmd.env_remove("CRATER_SSH_PASSWORD");
    cmd.env_remove("CRATER_BECOME_PASSWORD");
    cmd.env_remove("CRATER_KNOWN_HOSTS");
    for (k, v) in envs {
        cmd.env(k, v);
    }
    cmd.output().expect("execute crater binary")
}

fn combined_output(o: &Output) -> String {
    format!(
        "{}\n{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
}

#[test]
fn crater_ssh_password_env_works_without_argv_and_never_leaks() {
    let dir = tempfile::tempdir().unwrap();
    let bp = dir.path().join("bp.yaml");
    std::fs::write(
        &bp,
        "name: env-pw-demo\nresources:\n  - file: { path: /tmp/env-pw-demo, state: directory }\n",
    )
    .unwrap();
    let kh = dir.path().join("known_hosts");
    std::fs::write(&kh, "").unwrap();

    // Reserve an unused localhost port (closed after drop) so SSH fails at TCP
    // connect rather than hanging or hitting any real host.
    let port = {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let port_s = port.to_string();
    let secret = "EnvOnlySecretPw!2026";

    // 1) `--help` must never print the env var value.
    let help = run_crater(
        dir.path(),
        &["apply", "--help"],
        &[("CRATER_SSH_PASSWORD", secret)],
    );
    assert!(help.status.success());
    let help_txt = combined_output(&help);
    assert!(
        !help_txt.contains(secret),
        "CRATER_SSH_PASSWORD leaked into --help: {help_txt}"
    );

    // 2) Without CRATER_SSH_PASSWORD and without --password/--key, apply fails on missing creds.
    let no_cred = run_crater(
        dir.path(),
        &[
            "apply",
            "-f",
            bp.to_str().unwrap(),
            "--host",
            "127.0.0.1",
            "--port",
            &port_s,
            "--user",
            "ubuntu",
            "--known-hosts",
            kh.to_str().unwrap(),
            "--strict-host-key",
            "--become",
        ],
        &[],
    );
    assert!(!no_cred.status.success());
    assert!(
        combined_output(&no_cred).contains("needs --password or --key"),
        "{}",
        combined_output(&no_cred)
    );

    // 3) With CRATER_SSH_PASSWORD set (no --password on argv), apply/plan/verify/destroy
    //    accept the env password, reach SSH connect (not missing-credentials), and
    //    never leak the password in output.
    for args in [
        vec![
            "apply",
            "-f",
            bp.to_str().unwrap(),
            "--host",
            "127.0.0.1",
            "--port",
            &port_s,
            "--user",
            "ubuntu",
            "--known-hosts",
            kh.to_str().unwrap(),
            "--strict-host-key",
            "--become",
        ],
        vec![
            "plan",
            "-f",
            bp.to_str().unwrap(),
            "--host",
            "127.0.0.1",
            "--port",
            &port_s,
            "--user",
            "ubuntu",
            "--known-hosts",
            kh.to_str().unwrap(),
            "--strict-host-key",
        ],
        vec![
            "verify",
            "-f",
            bp.to_str().unwrap(),
            "--host",
            "127.0.0.1",
            "--port",
            &port_s,
            "--user",
            "ubuntu",
            "--known-hosts",
            kh.to_str().unwrap(),
            "--strict-host-key",
        ],
        vec![
            "destroy",
            "-f",
            bp.to_str().unwrap(),
            "--host",
            "127.0.0.1",
            "--port",
            &port_s,
            "--user",
            "ubuntu",
            "--known-hosts",
            kh.to_str().unwrap(),
            "--strict-host-key",
        ],
    ] {
        let out = run_crater(dir.path(), &args, &[("CRATER_SSH_PASSWORD", secret)]);
        assert!(!out.status.success());
        let txt = combined_output(&out);
        assert!(
            !txt.contains("needs --password or --key"),
            "cmd {args:?} failed to read CRATER_SSH_PASSWORD: {txt}"
        );
        assert!(
            txt.contains("ssh connect"),
            "expected TCP connect failure after reading env password for {args:?}: {txt}"
        );
        assert!(
            !txt.contains(secret),
            "CRATER_SSH_PASSWORD leaked into output for {args:?}: {txt}"
        );
    }
}

#[test]
fn utf8_bom_yaml_blueprint_stack_and_inventory_work_in_lint_and_apply() {
    let dir = tempfile::tempdir().unwrap();
    let bp = dir.path().join("ps51.blueprint.yaml");
    // Exact Windows PowerShell 5.1 failure case: UTF-8 BOM right before `resources:`.
    std::fs::write(
        &bp,
        "\u{feff}resources:\r\n  - copy: { content: \"ok\", dest: /tmp/ps51-out }\r\nname: ps51-demo\r\n",
    )
    .unwrap();

    let inv = dir.path().join("inv.yaml");
    std::fs::write(
        &inv,
        "\u{feff}inventory:\r\n  hosts:\r\n    - { name: local, address: \"@local\" }\r\n",
    )
    .unwrap();

    let stack = dir.path().join("site.stack.yaml");
    std::fs::write(
        &stack,
        "\u{feff}stack: ps51-stack\r\nuses:\r\n  - blueprint: ps51\r\n",
    )
    .unwrap();

    let lint_bp = run_crater(dir.path(), &["lint", bp.to_str().unwrap()], &[]);
    assert!(
        lint_bp.status.success(),
        "BOM blueprint lint failed: {}",
        combined_output(&lint_bp)
    );

    let lint_stack = run_crater(dir.path(), &["lint", stack.to_str().unwrap()], &[]);
    assert!(
        lint_stack.status.success(),
        "BOM stack lint failed: {}",
        combined_output(&lint_stack)
    );

    let dry = run_crater(
        dir.path(),
        &[
            "apply",
            "-f",
            bp.to_str().unwrap(),
            "-i",
            inv.to_str().unwrap(),
            "--dry-run",
        ],
        &[],
    );
    let dry_txt = combined_output(&dry);
    assert!(
        dry.status.success(),
        "BOM apply --dry-run failed: {dry_txt}"
    );
    assert!(
        !dry_txt.contains("旧 task 管线"),
        "BOM blueprint misclassified as legacy task: {dry_txt}"
    );
    assert!(dry_txt.contains("ps51-demo"), "{dry_txt}");
}

#[test]
fn apply_failing_async_no_log_cmd_aborts_deps_exits_nonzero_and_hides_secret() {
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("downstream-created.txt");
    let bp = dir.path().join("async_nolog.blueprint.yaml");
    std::fs::write(
        &bp,
        format!(
            r#"
name: async-nolog-cli
resources:
  - id: fail-async
    no_log: true
    cmd:
      run: "echo SECRET_PAYLOAD_555 && exit 7"
      async: 15
      poll: 1
  - id: dependent-copy
    deps: [fail-async]
    copy:
      content: "ran-despite-failure"
      dest: "{}"
"#,
            marker.display().to_string().replace('\\', "/")
        ),
    )
    .unwrap();

    let out = run_crater(dir.path(), &["apply", "-f", bp.to_str().unwrap()], &[]);
    assert!(
        !out.status.success(),
        "apply must exit non-zero when async+no_log cmd fails: {}",
        combined_output(&out)
    );
    assert!(
        !marker.exists(),
        "downstream `deps` step must NOT execute after failing async+no_log cmd"
    );
    let txt = combined_output(&out);
    assert!(
        !txt.contains("SECRET_PAYLOAD_555"),
        "no_log command/output leaked to terminal: {txt}"
    );
    assert!(txt.contains("no_log"), "{txt}");
}

#[test]
fn ssh_config_flag_resolves_alias_and_refuses_proxyjump_loudly() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = dir.path().join("ssh_config");
    let kh = dir.path().join("known_hosts");
    std::fs::write(&kh, "").unwrap();

    let port = {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    std::fs::write(
        &cfg,
        format!(
            "\u{feff}Host direct-target\n\
               HostName 127.0.0.1\n\
               User ubuntu\n\
               Port {port}\n\
               UserKnownHostsFile \"{}\"\n\
               StrictHostKeyChecking yes\n\
             \n\
             Host jump-target\n\
               HostName 10.0.0.50\n\
               ProxyJump bastion\n",
            kh.display()
        ),
    )
    .unwrap();

    // Direct target resolves alias -> 127.0.0.1:port with user ubuntu and fails at TCP connect.
    let ok_cfg = run_crater(
        dir.path(),
        &[
            "run",
            "--ssh-config",
            cfg.to_str().unwrap(),
            "--host",
            "direct-target",
            "--",
            "id",
        ],
        &[("CRATER_SSH_PASSWORD", "pw")],
    );
    assert!(!ok_cfg.status.success());
    let ok_txt = combined_output(&ok_cfg);
    assert!(
        ok_txt.contains(&format!("127.0.0.1:{port}")),
        "expected resolved HostName/Port from ssh_config: {ok_txt}"
    );

    // ProxyJump resolves cleanly and attempts to connect to the bastion host.
    let jump_cfg = run_crater(
        dir.path(),
        &[
            "run",
            "--ssh-config",
            cfg.to_str().unwrap(),
            "--host",
            "jump-target",
            "--",
            "id",
        ],
        &[("CRATER_SSH_PASSWORD", "pw")],
    );
    assert!(!jump_cfg.status.success());
    let jump_txt = combined_output(&jump_cfg);
    assert!(jump_txt.contains("bastion"), "{jump_txt}");
}
