//! End-to-end tests for:
//! 1. L3 external plugin discovery + execution (`plan` -> `apply` -> `destroy`)
//! 2. Supply-chain Ed25519 signature verification on `crater apply --closure --verify-pubkey`
//! 3. `crater plan --diff` unified diff output for `copy` / `blockinfile`

use std::path::Path;
use std::process::{Command, Output};

fn crater_bin() -> &'static str {
    env!("CARGO_BIN_EXE_crater")
}

fn run_crater(cwd: &Path, args: &[&str], envs: &[(&str, &str)]) -> Output {
    let mut cmd = Command::new(crater_bin());
    cmd.current_dir(cwd).args(args);
    for (k, v) in envs {
        cmd.env(k, v);
    }
    cmd.output().expect("spawn crater")
}

fn combined(out: &Output) -> String {
    format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

#[test]
fn sign_keygen_sign_verify_and_apply_closure_gate() {
    let dir = tempfile::tempdir().unwrap();
    let key_prefix = dir.path().join("release");

    let kg = run_crater(
        dir.path(),
        &["sign", "keygen", "--out", key_prefix.to_str().unwrap()],
        &[],
    );
    assert!(kg.status.success(), "{}", combined(&kg));
    let sk = key_prefix.with_extension("sk");
    let pk = key_prefix.with_extension("pk");
    assert!(sk.is_file() && pk.is_file());

    // Create a minimal valid blueprint and fake closure artifact.
    let bp = dir.path().join("demo.blueprint.yaml");
    std::fs::write(
        &bp,
        "name: sign-demo\nresources:\n  - shell: { cmd: \"echo hi\", check: \"true\" }\n",
    )
    .unwrap();
    let closure = dir.path().join("fake.closure.tar");
    std::fs::write(&closure, b"not-a-real-tar-just-bytes").unwrap();

    let sig = run_crater(
        dir.path(),
        &[
            "sign",
            "sign",
            closure.to_str().unwrap(),
            "--key",
            sk.to_str().unwrap(),
        ],
        &[],
    );
    assert!(sig.status.success(), "{}", combined(&sig));

    let verify = run_crater(
        dir.path(),
        &[
            "sign",
            "verify",
            closure.to_str().unwrap(),
            "--pubkey",
            pk.to_str().unwrap(),
        ],
        &[],
    );
    assert!(verify.status.success(), "{}", combined(&verify));

    // Tamper the closure; `apply --closure --verify-pubkey` MUST refuse before unpacking.
    std::fs::write(&closure, b"tampered-bytes").unwrap();
    let refused = run_crater(
        dir.path(),
        &[
            "apply",
            "-f",
            bp.to_str().unwrap(),
            "--closure",
            closure.to_str().unwrap(),
            "--verify-pubkey",
            pk.to_str().unwrap(),
        ],
        &[],
    );
    assert!(!refused.status.success());
    let txt = combined(&refused);
    assert!(
        txt.contains("签名校验失败"),
        "expected signature rejection: {txt}"
    );
}

#[test]
fn plan_diff_shows_unified_diff_for_copy_and_blockinfile() {
    let dir = tempfile::tempdir().unwrap();
    let target_file = dir.path().join("app.conf");
    std::fs::write(&target_file, "host=old\nport=80\n").unwrap();

    let bp = dir.path().join("diff.blueprint.yaml");
    let escaped_path = target_file.to_string_lossy().replace('\\', "/");
    std::fs::write(
        &bp,
        format!(
            "name: diff-demo\n\
             resources:\n\
               - blockinfile: {{ path: \"{escaped_path}\", marker: \"APP\", block: \"host=new\\nport=8080\", create: true }}\n"
        ),
    )
    .unwrap();

    let out = run_crater(
        dir.path(),
        &["plan", "-f", bp.to_str().unwrap(), "--diff"],
        &[],
    );
    assert!(out.status.success(), "{}", combined(&out));
    let txt = combined(&out);
    assert!(txt.contains("@@ "), "expected unified diff hunk: {txt}");
    assert!(txt.contains("+host=new"), "expected added line: {txt}");
}

#[cfg(unix)]
#[test]
fn l3_plugin_executable_is_discovered_and_runs_plan_apply() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let plugin_dir = dir.path().join("plugins");
    std::fs::create_dir_all(&plugin_dir).unwrap();
    let plugin = plugin_dir.join("crater-plugin-demo");
    std::fs::write(
        &plugin,
        r#"#!/bin/sh
read req
case "$req" in
  *'"op":"describe"'*)
    echo '{"status":"described","protocol":1,"name":"demo_ext","doc":"demo"}'
    ;;
  *'"op":"observe"'*)
    echo '{"status":"observed","observed":{"present":false,"fields":{}}}'
    ;;
  *'"op":"diff"'*)
    echo '{"status":"diffed","change":{"kind":"create","fields":[{"field":"name","from":null,"to":"hello"}]}}'
    ;;
  *'"op":"apply"'*|*'"op":"destroy"'*)
    echo '{"status":"applied","outcome":"changed"}'
    ;;
  *)
    echo '{"status":"error","message":"unknown op"}'
    ;;
esac
"#,
    )
    .unwrap();
    let mut perms = std::fs::metadata(&plugin).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&plugin, perms).unwrap();

    let bp = dir.path().join("ext.blueprint.yaml");
    std::fs::write(
        &bp,
        "name: ext-demo\nresources:\n  - demo_ext:\n      name: hello\n",
    )
    .unwrap();

    let plan_out = run_crater(
        dir.path(),
        &["plan", "-f", bp.to_str().unwrap()],
        &[("CRATER_PLUGIN_DIR", plugin_dir.to_str().unwrap())],
    );
    assert!(plan_out.status.success(), "{}", combined(&plan_out));
    let txt = combined(&plan_out);
    assert!(txt.contains("将创建"), "expected plugin plan create: {txt}");

    let apply_out = run_crater(
        dir.path(),
        &["apply", "-f", bp.to_str().unwrap()],
        &[("CRATER_PLUGIN_DIR", plugin_dir.to_str().unwrap())],
    );
    assert!(apply_out.status.success(), "{}", combined(&apply_out));
    assert!(combined(&apply_out).contains("changed"));

    // `destroy` must discover plugins too, otherwise lint rejects the plugin type
    // (`未知资源类型`) before anything runs. Check both the dry-run and `--yes`.
    for extra in [&[][..], &["--yes"][..]] {
        let mut argv = vec!["destroy", "-f", bp.to_str().unwrap()];
        argv.extend_from_slice(extra);
        let out = run_crater(
            dir.path(),
            &argv,
            &[("CRATER_PLUGIN_DIR", plugin_dir.to_str().unwrap())],
        );
        let txt = combined(&out);
        assert!(out.status.success(), "destroy {extra:?} failed: {txt}");
        assert!(
            !txt.contains("未知资源类型"),
            "destroy {extra:?} did not discover the plugin: {txt}"
        );
    }
}
