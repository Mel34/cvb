use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub fn create_rcfile() -> Result<PathBuf, String> {
    verify_cvb_bash()?;
    let parent_init =
        env::var_os("CVB_INIT_FILE").ok_or_else(|| "CVB: CVB_INIT_FILE is not set".to_string())?;

    env::var_os("CVB_PARENT_HISTORY_FILE")
        .ok_or_else(|| "CVB: CVB_PARENT_HISTORY_FILE is not set".to_string())?;

    env::var_os("CVB_HISTORY_FILE")
        .ok_or_else(|| "CVB: CVB_HISTORY_FILE is not set".to_string())?;

    env::var_os("CVB_CWD_FILE").ok_or_else(|| "CVB: CVB_CWD_FILE is not set".to_string())?;

    let runtime_dir = env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .ok_or_else(|| "CVB: XDG_RUNTIME_DIR is not set".to_string())?;

    let cvb_dir = runtime_dir.join("cvb");

    fs::create_dir_all(&cvb_dir).map_err(|error| {
        format!(
            "CVB: unable to create runtime directory {}: {error}",
            cvb_dir.display()
        )
    })?;

    let rcfile = cvb_dir.join(format!("rc-{}-{}", std::process::id(), timestamp_suffix()));

    let home = env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or_else(|| "CVB: HOME is not set".to_string())?;

    let bashrc = home.join(".bashrc");

    let control_script = control_script()?;
    let patch_function = patch_function();

    let content = format!(
        "set +o history\n\
         \n\
         if [[ -f {bashrc} ]]; then\n\
             source {bashrc}\n\
         fi\n\
         source {parent_init}\n\
         {control_script}\n\
         {patch_function}\n\
         \n\
         cvb_control_history_start\n",
        bashrc = bash_quote(&bashrc),
        parent_init = bash_quote(Path::new(&parent_init)),
        control_script = control_script,
        patch_function = patch_function,
    );

    fs::write(&rcfile, content).map_err(|error| {
        format!(
            "CVB: unable to create Bash rcfile {}: {error}",
            rcfile.display()
        )
    })?;

    Ok(rcfile)
}

include!(concat!(env!("OUT_DIR"), "/cvb_script_hashes.rs"));

fn verify_cvb_bash() -> Result<(), String> {
    use sha2::{Digest, Sha256};

    let loaded = env::var("CVB_BASH_SHA256")
        .map_err(|_| "CVB: CVB_BASH_SHA256 is not set; source cvb.bash again".to_string())?;

    if loaded != CVB_BASH_SHA256 {
        let source = env::var_os("CVB_BASH_SOURCE")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/usr/share/cvb/cvb.bash"));

        return Err(format!(
            "CVB: the parent shell has an older cvb.bash loaded\n  expected: {}\n  loaded:   {}\nRefresh it in this shell by running:\n  source {}\nAlternatively, start a new shell.",
            CVB_BASH_SHA256,
            loaded,
            bash_quote(&source),
        ));
    }

    let path = env::var_os("CVB_BASH_SOURCE")
        .map(PathBuf::from)
        .ok_or_else(|| "CVB: CVB_BASH_SOURCE is not set; source cvb.bash again".to_string())?;

    let contents = fs::read(&path).map_err(|error| {
        format!(
            "CVB: unable to read {} for fingerprint verification: {error}",
            path.display()
        )
    })?;

    let actual: String = Sha256::digest(&contents)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();

    if actual != CVB_BASH_SHA256 {
        return Err(format!(
            "CVB: on-disk cvb.bash fingerprint mismatch at {}\n  expected: {}\n  actual:   {}\nRebuild and reinstall CVB so the binary and installed scripts match.\nThen refresh the parent shell with:\n  source /usr/share/cvb/cvb.bash",
            path.display(),
            CVB_BASH_SHA256,
            actual,
        ));
    }

    Ok(())
}

fn control_script() -> Result<String, String> {
    use sha2::{Digest, Sha256};

    let installed = PathBuf::from("/usr/share/cvb/cvb-control.bash");

    // Integration tests and relocatable development builds can explicitly
    // select the script paired with this binary. Its content is still checked
    // against the build-time fingerprint below.
    let path = if let Some(override_path) = std::env::var_os("CVB_CONTROL_BASH_SOURCE") {
        PathBuf::from(override_path)
    } else if installed.is_file() {
        installed
    } else {
        #[cfg(debug_assertions)]
        {
            let development =
                PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("data/cvb-control.bash");
            if development.is_file() {
                development
            } else {
                return Err(
                    "CVB: unable to verify cvb-control.bash: script file not found".to_string(),
                );
            }
        }
        #[cfg(not(debug_assertions))]
        {
            return Err(
                "CVB: unable to verify cvb-control.bash: installed script file not found"
                    .to_string(),
            );
        }
    };

    let contents = fs::read(&path).map_err(|error| {
        format!(
            "CVB: unable to read {} for fingerprint verification: {error}",
            path.display()
        )
    })?;

    let actual: String = Sha256::digest(&contents)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();

    if actual != CVB_CONTROL_BASH_SHA256 {
        return Err(format!(
            "CVB: cvb-control.bash fingerprint mismatch at {}\n  expected: {}\n  actual:   {}\nRebuild and reinstall CVB.",
            path.display(),
            CVB_CONTROL_BASH_SHA256,
            actual
        ));
    }

    Ok(include_str!("../data/cvb-control.bash").to_string())
}

fn patch_function() -> String {
    r#"
patch() {
    local arg
    local dry_run=0
    local verbose=0

    for arg in "$@"; do
        [[ "$arg" == "--dry-run" ]] && dry_run=1
        [[ "$arg" == "--verbose" ]] && verbose=1
    done

    if (( dry_run && verbose == 0 )); then
        command patch --verbose "$@"
    else
        command patch "$@"
    fi
}
"#
    .to_string()
}

fn bash_quote(path: &Path) -> String {
    let value = path.to_string_lossy();
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn timestamp_suffix() -> u32 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.subsec_nanos())
        .unwrap_or(0)
}

#[cfg(test)]
mod exit_history_tests {
    use super::bash_quote;
    use std::fs;
    use std::io::Write;
    use std::path::PathBuf;
    use std::process::{Command, Stdio};
    use std::time::{SystemTime, UNIX_EPOCH};

    fn check_exit(
        ignore: &str,
        setup: &str,
        exit_command: &str,
        expected_status: i32,
        expected_history: &[&str],
    ) {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root =
            std::env::temp_dir().join(format!("cvb-exit-history-{}-{nonce}", std::process::id()));
        fs::create_dir_all(&root).unwrap();

        let history = root.join("history");
        let parent_history = root.join("parent-history");
        let rcfile = root.join("bashrc");
        let control = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("data/cvb-control.bash");

        fs::write(&history, "").unwrap();
        fs::write(&parent_history, "").unwrap();
        fs::write(
            &rcfile,
            format!(
                "set +o history\n\
                 HISTCONTROL=ignoreboth\n\
                 HISTSIZE=500\n\
                 HISTFILESIZE=500\n\
                 alias q=exit\n\
                 source {}\n\
                 cvb_control_history_start\n",
                bash_quote(&control)
            ),
        )
        .unwrap();

        let mut child = Command::new("setsid")
            .arg("bash")
            .arg("--noprofile")
            .arg("--rcfile")
            .arg(&rcfile)
            .arg("-i")
            .env("HOME", &root)
            .env("HISTIGNORE", ignore)
            .env("HISTFILE", &history)
            .env("CVB_HISTORY_FILE", &history)
            .env("CVB_PARENT_HISTORY_FILE", &parent_history)
            .env("CVB_CWD_FILE", root.join("cwd"))
            .env_remove("BASH_ENV")
            .env_remove("PROMPT_COMMAND")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();

        {
            let mut input = child.stdin.take().unwrap();
            if !setup.is_empty() {
                writeln!(input, "{setup}").unwrap();
            }
            if !exit_command.is_empty() {
                writeln!(input, "{exit_command}").unwrap();
            }
        }

        let output = child.wait_with_output().unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        let saved = fs::read_to_string(&history).unwrap();
        fs::remove_dir_all(&root).unwrap();

        assert_eq!(output.status.code(), Some(expected_status), "{stderr}");
        assert!(
            !stderr.contains("history position out of range"),
            "{stderr}"
        );
        assert_eq!(saved.lines().collect::<Vec<_>>(), expected_history);
    }

    #[test]
    fn ignored_exit_alias_preserves_history() {
        check_exit(
            "exit:q",
            "echo history-sentinel",
            "q",
            0,
            &["echo history-sentinel"],
        );
    }

    #[test]
    fn ignored_exit_with_empty_history() {
        check_exit("exit:q", "", "q", 0, &[]);
    }

    #[test]
    fn recorded_exit_alias_respects_bash_history() {
        check_exit(
            "",
            "echo history-sentinel",
            "q",
            0,
            &["echo history-sentinel", "q"],
        );
    }

    #[test]
    fn explicit_exit_preserves_status_and_history() {
        check_exit(
            "",
            "echo history-sentinel",
            "exit 7",
            7,
            &["echo history-sentinel", "exit 7"],
        );
    }

    #[test]
    fn disabled_history_exits_cleanly() {
        check_exit(
            "exit:q",
            "echo history-sentinel\nset +o history",
            "q",
            0,
            &["echo history-sentinel", "set +o history"],
        );
    }

    #[test]
    fn eof_preserves_history() {
        check_exit(
            "",
            "echo history-sentinel",
            "",
            0,
            &["echo history-sentinel"],
        );
    }
}

#[cfg(test)]
mod cwd_sync_tests {
    use super::bash_quote;
    use std::fs;
    use std::path::PathBuf;
    use std::process::{Command, Output};
    use std::time::{SystemTime, UNIX_EPOCH};

    fn test_directory(label: &str) -> PathBuf {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path =
            std::env::temp_dir().join(format!("cvb-cwd-{label}-{}-{nonce}", std::process::id()));
        fs::create_dir_all(&path).unwrap();
        path
    }

    fn run_bash(script: &str, env: &[(&str, &std::path::Path)]) -> Output {
        let mut command = Command::new("bash");
        command.args(["--noprofile", "--norc", "-c", script]);
        for (name, value) in env {
            command.env(name, value);
        }
        command.output().expect("bash must be available")
    }

    fn control_script() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("data/cvb-control.bash")
    }

    fn wrapper_script() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("data/cvb.bash")
    }

    #[test]
    fn exit_trap_records_final_directory_and_preserves_user_exit_trap() {
        let root = test_directory("exit");
        let first = root.join("first");
        let final_dir = root.join("final directory");
        let trap_dir = root.join("exit trap with 'quotes'\nand newline");
        let cwd_file = root.join("cwd state");
        let history_file = root.join("history");
        let exit_marker = root.join("user exit trap ran");
        fs::create_dir_all(&first).unwrap();
        fs::create_dir_all(&final_dir).unwrap();
        fs::create_dir_all(&trap_dir).unwrap();

        let script = format!(
            "trap 'printf called > \"$CVB_TEST_EXIT_MARKER\"; cd -- \"$CVB_TEST_TRAP_DIR\"' EXIT\n\
             source {} >/dev/null\n\
             set -o history\n\
             cd -- \"$CVB_TEST_FIRST\"\n\
             cvb_control_prompt >/dev/null\n\
             cd -- \"$CVB_TEST_FINAL\"\n\
             exit 23",
            bash_quote(&control_script())
        );
        let output = run_bash(
            &script,
            &[
                ("CVB_CWD_FILE", &cwd_file),
                ("CVB_TEST_FIRST", &first),
                ("CVB_TEST_FINAL", &final_dir),
                ("CVB_TEST_TRAP_DIR", &trap_dir),
                ("CVB_TEST_EXIT_MARKER", &exit_marker),
                ("HISTFILE", &history_file),
            ],
        );
        assert_eq!(
            output.status.code(),
            Some(23),
            "the user's EXIT trap must not replace the original exit status: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(exit_marker.exists(), "the user's EXIT trap must still run");

        let readback = format!("base64 -d < {}", bash_quote(&cwd_file));
        let output = Command::new("bash")
            .args(["--noprofile", "--norc", "-c", &readback])
            .output()
            .unwrap();
        assert!(output.status.success());
        assert_eq!(
            output.stdout.as_slice(),
            trap_dir.as_os_str().as_encoded_bytes()
        );

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn cvb_wrapper_returns_parent_shell_to_child_directory() {
        use std::os::unix::fs::PermissionsExt;

        let root = test_directory("wrapper");
        let parent = root.join("parent");
        let final_dir = root.join("child final with 'quotes'\nand newline");
        let runtime = root.join("runtime");
        let fake_bin = root.join("bin");
        fs::create_dir_all(&parent).unwrap();
        fs::create_dir_all(&final_dir).unwrap();
        fs::create_dir_all(&runtime).unwrap();
        fs::create_dir_all(&fake_bin).unwrap();

        let fake_cvb = fake_bin.join("cvb");
        let parent_exit_state = root.join("parent exit state");
        fs::write(
            &fake_cvb,
            "#!/usr/bin/env bash\nprintf '%s' \"$CVB_TEST_FINAL\" | base64 -w 0 > \"$CVB_CWD_FILE\"\nprintf '\\n' >> \"$CVB_CWD_FILE\"\nexit 7\n",
        )
        .unwrap();
        fs::set_permissions(&fake_cvb, fs::Permissions::from_mode(0o755)).unwrap();

        let mut path = fake_bin.as_os_str().to_os_string();
        path.push(":");
        path.push(std::env::var_os("PATH").unwrap_or_default());

        let script = format!(
            "set -e\ntrap 'printf \"BEGIN%sEND:%s:%s:%s\" \"$PWD\" \"${{CVB_CWD_FILE-unset}}\" \"${{CVB_ACTIVE-unset}}\" \"${{CVB_PARENT_HISTORY_FILE-unset}}\" > \"$CVB_TEST_PARENT_EXIT_STATE\"' EXIT\nset -o history\nsource {}\ncd -- \"$CVB_TEST_PARENT\"\ncvb\nprintf UNREACHABLE",
            bash_quote(&wrapper_script())
        );
        let output = Command::new("bash")
            .args(["--noprofile", "--norc", "-c", &script])
            .env("PATH", path)
            .env("XDG_RUNTIME_DIR", &runtime)
            .env("CVB_TEST_PARENT", &parent)
            .env("CVB_TEST_FINAL", &final_dir)
            .env("CVB_TEST_PARENT_EXIT_STATE", &parent_exit_state)
            .env("CVB_PARENT_HISTORY_FILE", "previous-parent-history")
            .env("CVB_CWD_FILE", "previous-cwd-file")
            .env_remove("CVB_ACTIVE")
            .env_remove("CVB_HISTORY_FILE")
            .env_remove("CVB_INIT_FILE")
            .env_remove("HISTFILE")
            .output()
            .unwrap();

        assert_eq!(
            output.status.code(),
            Some(7),
            "bash status was unexpected: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            fs::read(&parent_exit_state).unwrap(),
            format!(
                "BEGIN{}END:previous-cwd-file:unset:previous-parent-history",
                final_dir.display()
            )
            .as_bytes()
        );
        assert_eq!(
            fs::read_dir(runtime.join("cvb")).unwrap().count(),
            0,
            "the wrapper must clean up all handoff and shell-state files"
        );

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn parent_restore_uses_reported_path_and_falls_back_when_it_disappears() {
        let root = test_directory("restore");
        let parent = root.join("parent");
        let final_dir = root.join("final path with spaces");
        let cwd_file = root.join("cwd state");
        fs::create_dir_all(&parent).unwrap();
        fs::create_dir_all(&final_dir).unwrap();

        let write_state = "printf '%s' \"$CVB_TEST_FINAL\" | base64 -w 0 > \"$CVB_CWD_FILE\"; printf '\\n' >> \"$CVB_CWD_FILE\"";
        let output = run_bash(
            &write_state,
            &[("CVB_TEST_FINAL", &final_dir), ("CVB_CWD_FILE", &cwd_file)],
        );
        assert!(output.status.success());

        let restore = format!(
            "source {}; cd -- \"$CVB_TEST_PARENT\"; _cvb_restore_parent_directory \"$CVB_CWD_FILE\" \"$CVB_TEST_PARENT\" \"$CVB_TEST_PARENT\"; printf 'BEGIN%sEND' \"$PWD\"",
            bash_quote(&wrapper_script())
        );
        let output = run_bash(
            &restore,
            &[("CVB_CWD_FILE", &cwd_file), ("CVB_TEST_PARENT", &parent)],
        );
        assert!(output.status.success());
        assert_eq!(
            output.stdout.as_slice(),
            format!("BEGIN{}END", final_dir.display()).as_bytes()
        );

        fs::remove_dir_all(&final_dir).unwrap();
        let output = run_bash(
            &restore,
            &[("CVB_CWD_FILE", &cwd_file), ("CVB_TEST_PARENT", &parent)],
        );
        assert!(output.status.success());
        assert_eq!(
            output.stdout.as_slice(),
            format!("BEGIN{}END", parent.display()).as_bytes()
        );

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn cwd_handoff_is_data_and_never_executes_shell_content() {
        let root = test_directory("data-only");
        let parent = root.join("parent");
        let cwd_file = root.join("malicious cwd state");
        let marker = root.join("must not be created");
        fs::create_dir_all(&parent).unwrap();
        fs::write(&cwd_file, format!("$(touch '{}')", marker.display())).unwrap();

        let script = format!(
            "source {}; cd -- \"$CVB_TEST_PARENT\"; _cvb_restore_parent_directory \"$CVB_CWD_FILE\" \"$CVB_TEST_PARENT\" \"$CVB_TEST_PARENT\"; printf 'BEGIN%sEND' \"$PWD\"",
            bash_quote(&wrapper_script())
        );
        let output = run_bash(
            &script,
            &[("CVB_CWD_FILE", &cwd_file), ("CVB_TEST_PARENT", &parent)],
        );
        assert!(output.status.success());
        assert_eq!(
            output.stdout.as_slice(),
            format!("BEGIN{}END", parent.display()).as_bytes()
        );
        assert!(
            !marker.exists(),
            "cwd handoff contents must never be evaluated"
        );

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn valid_child_directory_wins_when_original_parent_was_deleted() {
        let root = test_directory("child-wins");
        let parent = root.join("parent to delete");
        let final_dir = root.join("child final directory");
        let home = root.join("home fallback");
        let cwd_file = root.join("cwd state");
        fs::create_dir_all(&parent).unwrap();
        fs::create_dir_all(&final_dir).unwrap();
        fs::create_dir_all(&home).unwrap();

        let write_state = "printf '%s' \"$CVB_TEST_FINAL\" | base64 -w 0 > \"$CVB_CWD_FILE\"; printf '\\n' >> \"$CVB_CWD_FILE\"";
        let output = run_bash(
            write_state,
            &[("CVB_TEST_FINAL", &final_dir), ("CVB_CWD_FILE", &cwd_file)],
        );
        assert!(output.status.success());

        let script = format!(
            "source {}; cd -- \"$CVB_TEST_PARENT\"; rm -rf -- \"$CVB_TEST_PARENT\"; _cvb_restore_parent_directory \"$CVB_CWD_FILE\" \"$CVB_TEST_PARENT\" \"$CVB_TEST_PARENT\"; printf 'BEGIN%sEND' \"$PWD\"",
            bash_quote(&wrapper_script())
        );
        let output = run_bash(
            &script,
            &[
                ("CVB_CWD_FILE", &cwd_file),
                ("CVB_TEST_PARENT", &parent),
                ("HOME", &home),
            ],
        );
        assert!(output.status.success());
        assert_eq!(
            output.stdout.as_slice(),
            format!("BEGIN{}END", final_dir.display()).as_bytes()
        );

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn deleted_parent_directory_falls_back_to_home() {
        let root = test_directory("deleted-parent");
        let parent = root.join("parent to delete");
        let home = root.join("home fallback");
        let cwd_file = root.join("empty cwd state");
        fs::create_dir_all(&parent).unwrap();
        fs::create_dir_all(&home).unwrap();
        fs::write(&cwd_file, "").unwrap();

        let script = format!(
            "source {}; cd -- \"$CVB_TEST_PARENT\"; rm -rf -- \"$CVB_TEST_PARENT\"; _cvb_restore_parent_directory \"$CVB_CWD_FILE\" \"$CVB_TEST_PARENT\" \"$CVB_TEST_PARENT\"; printf 'BEGIN%sEND' \"$PWD\"",
            bash_quote(&wrapper_script())
        );
        let output = run_bash(
            &script,
            &[
                ("CVB_CWD_FILE", &cwd_file),
                ("CVB_TEST_PARENT", &parent),
                ("HOME", &home),
            ],
        );
        assert!(
            output.status.success(),
            "bash failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            output.stdout.as_slice(),
            format!("BEGIN{}END", home.display()).as_bytes()
        );

        fs::remove_dir_all(root).unwrap();
    }
}
