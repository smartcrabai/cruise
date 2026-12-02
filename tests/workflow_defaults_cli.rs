use std::path::Path;
#[cfg(unix)]
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

use tempfile::TempDir;

fn cruise(home: &std::path::Path, cwd: &std::path::Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_cruise"));
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().starts_with("CRUISE_") {
            command.env_remove(name);
        }
    }
    command
        .env("HOME", home)
        .env("CRUISE_UI_LANGUAGE", "en")
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("XDG_DATA_HOME", home.join("data"))
        .env("XDG_STATE_HOME", home.join("state"))
        .env("GIT_CONFIG_COUNT", "0")
        .env_remove("JCODE_MODEL")
        .env("JCODE_HOME", home.join("jcode-home"))
        .current_dir(cwd);
    command
}

fn text(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn project_with_workflow(defaults: &str) -> (TempDir, TempDir) {
    let home = TempDir::new().unwrap_or_else(|e| panic!("tempdir: {e}"));
    let project = TempDir::new().unwrap_or_else(|e| panic!("tempdir: {e}"));
    std::fs::create_dir_all(project.path().join(".cruise")).unwrap_or_else(|e| panic!("{e}"));
    std::fs::write(project.path().join(".cruise/default.yaml"), defaults)
        .unwrap_or_else(|e| panic!("{e}"));
    std::fs::write(
        project.path().join("workflow.yaml"),
        "command: [echo]\nsteps:\n  main-step:\n    command: echo main\n",
    )
    .unwrap_or_else(|e| panic!("{e}"));
    (home, project)
}

fn workflow_for_jcode(sdk: Option<&str>) -> String {
    format!(
        "{}steps:\n  main-step:\n    prompt: perform the requested task\n",
        sdk.map_or_else(String::new, |sdk| format!("sdk: {sdk}\n"))
    )
}

#[cfg(unix)]
fn sh_quote(path: &Path) -> String {
    format!("'{}'", path.to_string_lossy().replace('\'', "'\\''"))
}

#[cfg(unix)]
fn prepend_command_path(command: &mut Command, bin: &Path) {
    let mut paths = vec![bin.to_path_buf()];
    paths.extend(std::env::split_paths(
        &std::env::var_os("PATH").unwrap_or_default(),
    ));
    command.env(
        "PATH",
        std::env::join_paths(paths).unwrap_or_else(|error| panic!("{error}")),
    );
}

#[cfg(unix)]
fn install_jcode_marker(command: &mut Command, home: &Path, marker: &Path) {
    let bin = home.join("bin");
    std::fs::create_dir_all(&bin).unwrap_or_else(|error| panic!("{error}"));
    let executable = bin.join("jcode");
    cruise::test_support::write_executable_script(
        &executable,
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"${{JCODE_MODEL-<unset>}}\" >> {}\nexit 0\n",
            sh_quote(marker)
        ),
    );

    prepend_command_path(command, &bin);
}

#[cfg(unix)]
fn write_app_config(home: &Path, contents: &str) {
    let path = home.join("config/cruise/config.json");
    std::fs::create_dir_all(path.parent().unwrap_or_else(|| panic!("app config parent")))
        .unwrap_or_else(|error| panic!("create app config directory: {error}"));
    std::fs::write(path, contents).unwrap_or_else(|error| panic!("write app config: {error}"));
}

#[cfg(unix)]
fn install_model_recorder(command: &mut Command, home: &Path, marker: &Path) {
    let bin = home.join("bin");
    std::fs::create_dir_all(&bin).unwrap_or_else(|error| panic!("{error}"));
    let executable = bin.join("model-recorder");
    cruise::test_support::write_executable_script(
        &executable,
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"${{1-<unset>}}\" >> {}\ncat >/dev/null\nprintf '# Plan\\n\\n- complete\\n'\n",
            sh_quote(marker)
        ),
    );
    prepend_command_path(command, &bin);
}

#[cfg(unix)]
fn write_model_workflow(project: &Path, model: Option<&str>) {
    let model_line = model.map_or_else(String::new, |model| format!("model: {model}\n"));
    let workflow = format!(
        "command: [model-recorder, '{{model}}']\n{model_line}steps:\n  main-step:\n    prompt: perform the main task\n    next: step-override\n  step-override:\n    model: step/model\n    prompt: perform the step-specific task\n"
    );
    std::fs::write(project.join("workflow.yaml"), workflow)
        .unwrap_or_else(|error| panic!("write model workflow: {error}"));
}

fn assert_missing_model_diagnostic(output: &Output, user_file: &Path) {
    assert!(
        !output.status.success(),
        "execution must stop before the prompt"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    let diagnostic = stderr.to_ascii_lowercase().replace('\\', "/");
    let user_path = user_file.display().to_string().replace('\\', "/");
    for required in [
        "jcode",
        "model",
        "default.yaml",
        user_path.as_str(),
        "provider/model",
        "cruise_model",
        "plan_model",
    ] {
        assert!(
            diagnostic.contains(&required.to_ascii_lowercase()),
            "missing required model-setup guidance {required:?} in stderr:\n{stderr}"
        );
    }
}

fn assert_null_model_template(path: &Path) {
    let content = std::fs::read_to_string(path).unwrap_or_else(|error| panic!("{error}"));
    assert!(
        content.contains("provider/model"),
        "format comment missing: {content}"
    );
    assert!(
        content.contains("model: null"),
        "null placeholder missing: {content}"
    );
    assert!(
        !content.contains("<your-model>"),
        "template must not contain an executable placeholder"
    );
    let parsed: serde_yaml::Value = serde_yaml::from_str(&content)
        .unwrap_or_else(|error| panic!("template is not valid YAML: {error}"));
    let mapping = parsed
        .as_mapping()
        .unwrap_or_else(|| panic!("template must be a YAML mapping: {parsed:?}"));
    assert!(
        parsed["model"].is_null(),
        "model placeholder must be YAML null"
    );
    assert_eq!(
        mapping.len(),
        1,
        "shared defaults template must not select a backend or contain workflow-only keys"
    );
}

#[test]
fn exec_dry_run_lists_pre_steps_before_main_steps() {
    let (home, project) =
        project_with_workflow("pre_steps:\n  setup:\n    command: mise trust || true\n");
    let output = cruise(home.path(), project.path())
        .args(["exec", "--dry-run", "--config", "workflow.yaml"])
        .output()
        .unwrap_or_else(|e| panic!("run cruise: {e}"));
    let terminal = text(&output);
    assert!(output.status.success(), "{terminal}");
    let pre = terminal
        .find("pre/setup")
        .unwrap_or_else(|| panic!("pre/setup missing:\n{terminal}"));
    let main = terminal
        .find("main-step")
        .unwrap_or_else(|| panic!("main-step missing:\n{terminal}"));
    assert!(pre < main, "pre step must come first:\n{terminal}");
}

#[test]
fn defaults_file_with_workflow_only_key_fails_with_path_and_key() {
    let (home, project) = project_with_workflow("steps:\n  x:\n    command: echo\n");
    let output = cruise(home.path(), project.path())
        .args(["exec", "--dry-run", "--config", "workflow.yaml"])
        .output()
        .unwrap_or_else(|e| panic!("run cruise: {e}"));
    let terminal = text(&output);
    assert!(!output.status.success(), "{terminal}");
    assert!(terminal.contains("default.yaml"), "{terminal}");
    assert!(terminal.contains("steps"), "{terminal}");
}

#[test]
fn workflow_eject_tdd_to_project_writes_named_workflow_file() {
    let home = TempDir::new().unwrap_or_else(|e| panic!("tempdir: {e}"));
    let project = TempDir::new().unwrap_or_else(|e| panic!("tempdir: {e}"));
    let output = cruise(home.path(), project.path())
        .args(["workflow", "eject", "tdd", "--to", "project"])
        .output()
        .unwrap_or_else(|e| panic!("run cruise: {e}"));
    assert!(output.status.success(), "{}", text(&output));
    assert!(project.path().join(".cruise/tdd.yaml").is_file());
    assert!(!project.path().join(".cruise/default.yaml").exists());
}

#[test]
fn missing_jcode_model_creates_user_template_and_stops_for_explicit_and_implicit_jcode() {
    for sdk in [Some("jcode"), None] {
        let home = TempDir::new().unwrap_or_else(|error| panic!("tempdir: {error}"));
        let project = TempDir::new().unwrap_or_else(|error| panic!("tempdir: {error}"));
        let project_defaults = project.path().join(".cruise/default.yaml");
        std::fs::create_dir_all(project.path().join(".cruise"))
            .unwrap_or_else(|error| panic!("{error}"));
        std::fs::write(
            project.path().join("workflow.yaml"),
            workflow_for_jcode(sdk),
        )
        .unwrap_or_else(|error| panic!("{error}"));
        cruise::test_support::init_git_repo(project.path());
        let user_file = home.path().join("config/cruise/default.yaml");
        let marker = home.path().join("jcode-started");
        let mut command = cruise(home.path(), project.path());
        #[cfg(unix)]
        {
            install_jcode_marker(&mut command, home.path(), &marker);
            // Match Windows' main-stack budget without changing the test process.
            let mut bounded = Command::new("/bin/sh");
            bounded.args(["-c", "ulimit -s 1024; exec \"$@\"", "cruise-stack"]);
            bounded.arg(command.get_program());
            if let Some(cwd) = command.get_current_dir() {
                bounded.current_dir(cwd);
            }
            for (key, value) in command.get_envs() {
                if let Some(value) = value {
                    bounded.env(key, value);
                } else {
                    bounded.env_remove(key);
                }
            }
            command = bounded;
        }
        let output = command
            .args(["exec", "--config", "workflow.yaml"])
            .env("JCODE_MODEL", "backend/default-model")
            .output()
            .unwrap_or_else(|error| panic!("run cruise: {error}"));

        assert_missing_model_diagnostic(&output, &user_file);
        assert!(
            String::from_utf8_lossy(&output.stderr)
                .to_ascii_lowercase()
                .contains("creat"),
            "first-run diagnostic must report template creation"
        );
        assert_null_model_template(&user_file);
        assert!(
            !project_defaults.exists(),
            "project defaults must not be auto-created"
        );
        #[cfg(unix)]
        assert!(
            !marker.exists(),
            "a missing-model request must not launch jcode"
        );
        let stderr = String::from_utf8_lossy(&output.stderr).to_ascii_lowercase();
        assert!(
            !stderr.contains("model: default model (jcode)"),
            "missing Cruise model must not be reported as a selected backend default: {stderr}"
        );
    }
}

#[test]
fn unedited_null_template_rejects_again_without_rewriting_or_starting_jcode() {
    let home = TempDir::new().unwrap_or_else(|error| panic!("tempdir: {error}"));
    let project = TempDir::new().unwrap_or_else(|error| panic!("tempdir: {error}"));
    let user_file = home.path().join("config/cruise/default.yaml");
    std::fs::create_dir_all(
        user_file
            .parent()
            .unwrap_or_else(|| panic!("user config parent")),
    )
    .unwrap_or_else(|error| panic!("{error}"));
    let original = "# keep this comment\nmodel: null\n";
    std::fs::write(&user_file, original).unwrap_or_else(|error| panic!("{error}"));
    std::fs::write(
        project.path().join("workflow.yaml"),
        workflow_for_jcode(Some("jcode")),
    )
    .unwrap_or_else(|error| panic!("{error}"));
    cruise::test_support::init_git_repo(project.path());
    let marker = home.path().join("jcode-started");
    let mut command = cruise(home.path(), project.path());
    #[cfg(unix)]
    install_jcode_marker(&mut command, home.path(), &marker);

    let output = command
        .args(["exec", "--config", "workflow.yaml"])
        .output()
        .unwrap_or_else(|error| panic!("run cruise: {error}"));

    assert_missing_model_diagnostic(&output, &user_file);
    let diagnostic = String::from_utf8_lossy(&output.stderr).to_ascii_lowercase();
    assert!(
        diagnostic.contains("exist") || diagnostic.contains("keep"),
        "{diagnostic}"
    );
    assert_eq!(
        std::fs::read_to_string(&user_file).unwrap_or_default(),
        original
    );
    #[cfg(unix)]
    assert!(
        !marker.exists(),
        "the SDK must not start while model remains null"
    );
}

#[test]
fn existing_user_defaults_are_preserved_when_the_jcode_model_is_missing() {
    for original in [
        "",
        "# user comment\n",
        "env:\n  KEEP: value\n",
        "pre_steps:\n  setup:\n    command: echo setup\n",
    ] {
        let home = TempDir::new().unwrap_or_else(|error| panic!("tempdir: {error}"));
        let project = TempDir::new().unwrap_or_else(|error| panic!("tempdir: {error}"));
        let user_file = home.path().join("config/cruise/default.yaml");
        std::fs::create_dir_all(
            user_file
                .parent()
                .unwrap_or_else(|| panic!("user config parent")),
        )
        .unwrap_or_else(|error| panic!("{error}"));
        std::fs::write(&user_file, original).unwrap_or_else(|error| panic!("{error}"));
        std::fs::write(
            project.path().join("workflow.yaml"),
            workflow_for_jcode(Some("jcode")),
        )
        .unwrap_or_else(|error| panic!("{error}"));
        cruise::test_support::init_git_repo(project.path());
        let mut command = cruise(home.path(), project.path());
        #[cfg(unix)]
        install_jcode_marker(
            &mut command,
            home.path(),
            &home.path().join("jcode-started"),
        );

        let output = command
            .args(["exec", "--config", "workflow.yaml"])
            .output()
            .unwrap_or_else(|error| panic!("run cruise: {error}"));

        assert_missing_model_diagnostic(&output, &user_file);
        assert_eq!(
            std::fs::read_to_string(&user_file).unwrap_or_default(),
            original,
            "existing defaults must remain byte-for-byte unchanged"
        );
    }
}

#[cfg(unix)]
#[test]
fn existing_user_defaults_symlink_is_not_replaced() {
    use std::os::unix::fs::symlink;

    let home = TempDir::new().unwrap_or_else(|error| panic!("tempdir: {error}"));
    let project = TempDir::new().unwrap_or_else(|error| panic!("tempdir: {error}"));
    let user_dir = home.path().join("config/cruise");
    std::fs::create_dir_all(&user_dir).unwrap_or_else(|error| panic!("{error}"));
    let target = home.path().join("external-defaults.yaml");
    let original = "# symlink target stays intact\n";
    std::fs::write(&target, original).unwrap_or_else(|error| panic!("{error}"));
    let user_file = user_dir.join("default.yaml");
    symlink(&target, &user_file).unwrap_or_else(|error| panic!("{error}"));
    std::fs::write(
        project.path().join("workflow.yaml"),
        workflow_for_jcode(Some("jcode")),
    )
    .unwrap_or_else(|error| panic!("{error}"));
    cruise::test_support::init_git_repo(project.path());
    let mut command = cruise(home.path(), project.path());
    install_jcode_marker(
        &mut command,
        home.path(),
        &home.path().join("jcode-started"),
    );

    let output = command
        .args(["exec", "--config", "workflow.yaml"])
        .output()
        .unwrap_or_else(|error| panic!("run cruise: {error}"));

    assert_missing_model_diagnostic(&output, &user_file);
    assert!(
        std::fs::symlink_metadata(&user_file)
            .unwrap_or_else(|error| panic!("{error}"))
            .file_type()
            .is_symlink()
    );
    assert_eq!(
        std::fs::read_to_string(target).unwrap_or_default(),
        original
    );
}

#[test]
fn malformed_existing_user_defaults_keeps_the_yaml_parse_error_without_replacement() {
    let home = TempDir::new().unwrap_or_else(|error| panic!("tempdir: {error}"));
    let project = TempDir::new().unwrap_or_else(|error| panic!("tempdir: {error}"));
    let user_file = home.path().join("config/cruise/default.yaml");
    std::fs::create_dir_all(
        user_file
            .parent()
            .unwrap_or_else(|| panic!("user config parent")),
    )
    .unwrap_or_else(|error| panic!("{error}"));
    let original = "model: [broken\n";
    std::fs::write(&user_file, original).unwrap_or_else(|error| panic!("{error}"));
    std::fs::write(
        project.path().join("workflow.yaml"),
        workflow_for_jcode(Some("jcode")),
    )
    .unwrap_or_else(|error| panic!("{error}"));

    let output = cruise(home.path(), project.path())
        .args(["exec", "--config", "workflow.yaml"])
        .output()
        .unwrap_or_else(|error| panic!("run cruise: {error}"));

    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr).to_ascii_lowercase();
    assert!(
        stderr.contains("parse"),
        "expected the existing YAML parse error: {stderr}"
    );
    assert_eq!(
        std::fs::read_to_string(user_file).unwrap_or_default(),
        original
    );
}

#[test]
fn concurrent_missing_model_runs_create_one_complete_user_template() {
    let home = TempDir::new().unwrap_or_else(|error| panic!("tempdir: {error}"));
    let project = TempDir::new().unwrap_or_else(|error| panic!("tempdir: {error}"));
    std::fs::write(
        project.path().join("workflow.yaml"),
        workflow_for_jcode(Some("jcode")),
    )
    .unwrap_or_else(|error| panic!("{error}"));
    cruise::test_support::init_git_repo(project.path());
    let user_file = home.path().join("config/cruise/default.yaml");
    let mut children = Vec::new();
    for index in 0..2 {
        let mut command = cruise(home.path(), project.path());
        #[cfg(unix)]
        install_jcode_marker(
            &mut command,
            home.path(),
            &home.path().join(format!("jcode-started-{index}")),
        );
        children.push(
            command
                .args(["exec", "--config", "workflow.yaml"])
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap_or_else(|error| panic!("spawn cruise: {error}")),
        );
    }

    let mut diagnostics = Vec::new();
    for child in children {
        let output = child
            .wait_with_output()
            .unwrap_or_else(|error| panic!("wait for cruise: {error}"));
        assert_missing_model_diagnostic(&output, &user_file);
        diagnostics.push(String::from_utf8_lossy(&output.stderr).to_ascii_lowercase());
    }

    assert_null_model_template(&user_file);
    assert_eq!(
        diagnostics
            .iter()
            .filter(|message| message.contains("creat"))
            .count(),
        1,
        "exactly one racing request must report creating the template: {diagnostics:?}"
    );
    assert!(
        diagnostics.iter().any(|message| message.contains("exist")),
        "the other racing request must report preserving the file: {diagnostics:?}"
    );
    #[cfg(unix)]
    for index in 0..2 {
        assert!(!home.path().join(format!("jcode-started-{index}")).exists());
    }
}

#[test]
fn dry_run_workflow_list_and_draft_do_not_create_model_defaults() {
    let home = TempDir::new().unwrap_or_else(|error| panic!("tempdir: {error}"));
    let project = TempDir::new().unwrap_or_else(|error| panic!("tempdir: {error}"));
    std::fs::write(
        project.path().join("workflow.yaml"),
        workflow_for_jcode(Some("jcode")),
    )
    .unwrap_or_else(|error| panic!("{error}"));
    let user_file = home.path().join("config/cruise/default.yaml");

    let dry_run = cruise(home.path(), project.path())
        .args(["exec", "--dry-run", "--config", "workflow.yaml"])
        .output()
        .unwrap_or_else(|error| panic!("run dry-run: {error}"));
    assert!(dry_run.status.success(), "{}", text(&dry_run));
    assert!(!user_file.exists());

    let listing = cruise(home.path(), project.path())
        .args(["workflow", "list"])
        .output()
        .unwrap_or_else(|error| panic!("run workflow list: {error}"));
    assert!(listing.status.success(), "{}", text(&listing));
    assert!(!user_file.exists());

    let draft = cruise(home.path(), project.path())
        .args(["draft", "draft input", "--config", "workflow.yaml"])
        .output()
        .unwrap_or_else(|error| panic!("run draft: {error}"));
    assert!(draft.status.success(), "{}", text(&draft));
    assert!(
        !user_file.exists(),
        "drafting must not initialize model defaults"
    );
}

#[cfg(unix)]
#[test]
fn command_backend_without_a_model_executes_without_creating_user_defaults() {
    let home = TempDir::new().unwrap_or_else(|error| panic!("tempdir: {error}"));
    let project = TempDir::new().unwrap_or_else(|error| panic!("tempdir: {error}"));
    std::fs::write(
        project.path().join("workflow.yaml"),
        "command: [sh, -c, 'cat >/dev/null; printf command-ran']\nsteps:\n  main-step:\n    prompt: perform task\n",
    )
    .unwrap_or_else(|error| panic!("{error}"));
    cruise::test_support::init_git_repo(project.path());

    let output = cruise(home.path(), project.path())
        .args(["exec", "--config", "workflow.yaml"])
        .output()
        .unwrap_or_else(|error| panic!("run command backend: {error}"));

    assert!(output.status.success(), "{}", text(&output));
    assert!(text(&output).contains("command-ran"));
    assert!(!home.path().join("config/cruise/default.yaml").exists());
    assert!(!project.path().join(".cruise/default.yaml").exists());
}

#[cfg(unix)]
#[test]
fn configured_user_model_recovers_a_fresh_request_without_mutating_defaults() {
    let home = TempDir::new().unwrap_or_else(|error| panic!("tempdir: {error}"));
    let project = TempDir::new().unwrap_or_else(|error| panic!("tempdir: {error}"));
    std::fs::write(
        project.path().join("workflow.yaml"),
        workflow_for_jcode(Some("jcode")),
    )
    .unwrap_or_else(|error| panic!("{error}"));
    cruise::test_support::init_git_repo(project.path());
    let user_file = home.path().join("config/cruise/default.yaml");
    let bin = home.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap_or_else(|error| panic!("{error}"));
    let marker = home.path().join("model-received");
    cruise::test_support::write_executable_script(
        &bin.join("model-recorder"),
        &format!(
            "#!/bin/sh\nprintf '%s' \"$1\" > {}\nexit 0\n",
            sh_quote(&marker)
        ),
    );
    let mut missing_command = cruise(home.path(), project.path());
    prepend_command_path(&mut missing_command, &bin);
    let missing_model = missing_command
        .args(["exec", "--config", "workflow.yaml"])
        .output()
        .unwrap_or_else(|error| panic!("run missing-model request: {error}"));
    assert_missing_model_diagnostic(&missing_model, &user_file);
    assert_null_model_template(&user_file);

    let template = std::fs::read_to_string(&user_file).unwrap_or_else(|error| panic!("{error}"));
    let configured = template.replacen("model: null", "model: anthropic/recovery-test", 1);
    assert_ne!(
        configured, template,
        "the generated model placeholder must be replaced"
    );
    std::fs::write(&user_file, configured.as_bytes()).unwrap_or_else(|error| panic!("{error}"));
    let configured_bytes = std::fs::read(&user_file).unwrap_or_else(|error| panic!("{error}"));

    std::fs::write(
        project.path().join("workflow.yaml"),
        "command: [model-recorder, '{model}']\nsteps:\n  main-step:\n    prompt: perform the requested task\n",
    )
    .unwrap_or_else(|error| panic!("{error}"));
    let mut command = cruise(home.path(), project.path());
    prepend_command_path(&mut command, &bin);
    let recovered = command
        .args(["exec", "--config", "workflow.yaml"])
        .output()
        .unwrap_or_else(|error| panic!("run recovered request: {error}"));

    assert!(recovered.status.success(), "{}", text(&recovered));
    assert_eq!(
        std::fs::read(&marker).unwrap_or_else(|error| panic!("{error}")),
        b"anthropic/recovery-test",
        "the resolved user-default model must reach the non-network runner"
    );
    assert_eq!(
        std::fs::read(&user_file).unwrap_or_else(|error| panic!("{error}")),
        configured_bytes,
        "a recovered request must leave the user defaults byte-for-byte unchanged"
    );
}

#[cfg(unix)]
#[test]
fn app_config_models_reach_exec_and_planning_with_existing_precedence() {
    let home = TempDir::new().unwrap_or_else(|error| panic!("tempdir: {error}"));
    let project = TempDir::new().unwrap_or_else(|error| panic!("tempdir: {error}"));
    cruise::test_support::init_git_repo(project.path());
    let marker = home.path().join("selected-models");
    write_model_workflow(project.path(), None);
    write_app_config(
        home.path(),
        r#"{"model":["app/primary","app/fallback"],"plan_model":["plan/app-primary","plan/app-fallback"]}"#,
    );

    let run_exec = |env_model: Option<&str>| {
        let mut command = cruise(home.path(), project.path());
        install_model_recorder(&mut command, home.path(), &marker);
        if let Some(model) = env_model {
            command.env("CRUISE_MODEL", model);
        }
        command
            .args(["exec", "--config", "workflow.yaml"])
            .output()
            .unwrap_or_else(|error| panic!("run model exec: {error}"))
    };
    let recorded_models = || {
        std::fs::read_to_string(&marker)
            .unwrap_or_else(|error| panic!("read selected models: {error}"))
            .lines()
            .map(str::to_string)
            .collect::<Vec<_>>()
    };

    let app_list = run_exec(None);
    assert!(app_list.status.success(), "{}", text(&app_list));
    assert_eq!(recorded_models(), ["app/primary", "step/model"]);

    write_app_config(home.path(), r#"{"model":"app/scalar"}"#);
    std::fs::remove_file(&marker).unwrap_or_else(|error| panic!("clear model marker: {error}"));
    let app_scalar = run_exec(None);
    assert!(app_scalar.status.success(), "{}", text(&app_scalar));
    assert_eq!(recorded_models(), ["app/scalar", "step/model"]);

    let user_defaults = home.path().join("config/cruise/default.yaml");
    std::fs::create_dir_all(
        user_defaults
            .parent()
            .unwrap_or_else(|| panic!("user config parent")),
    )
    .unwrap_or_else(|error| panic!("create user config directory: {error}"));
    std::fs::write(&user_defaults, "model: user/default\n")
        .unwrap_or_else(|error| panic!("write user defaults: {error}"));
    let project_defaults = project.path().join(".cruise/default.yaml");
    std::fs::create_dir_all(
        project_defaults
            .parent()
            .unwrap_or_else(|| panic!("project config parent")),
    )
    .unwrap_or_else(|error| panic!("create project config directory: {error}"));
    std::fs::write(&project_defaults, "model: project/default\n")
        .unwrap_or_else(|error| panic!("write project defaults: {error}"));
    write_app_config(home.path(), r#"{"model":["app/primary","app/fallback"]}"#);
    write_model_workflow(project.path(), None);
    std::fs::remove_file(&marker).unwrap_or_else(|error| panic!("clear model marker: {error}"));
    let project_default = run_exec(None);
    assert!(
        project_default.status.success(),
        "{}",
        text(&project_default)
    );
    assert_eq!(recorded_models(), ["project/default", "step/model"]);

    write_model_workflow(project.path(), Some("workflow/model"));
    std::fs::remove_file(&marker).unwrap_or_else(|error| panic!("clear model marker: {error}"));
    let workflow_model = run_exec(None);
    assert!(workflow_model.status.success(), "{}", text(&workflow_model));
    assert_eq!(recorded_models(), ["workflow/model", "step/model"]);

    std::fs::remove_file(&marker).unwrap_or_else(|error| panic!("clear model marker: {error}"));
    let environment_model = run_exec(Some("env/model"));
    assert!(
        environment_model.status.success(),
        "{}",
        text(&environment_model)
    );
    assert_eq!(recorded_models(), ["env/model", "step/model"]);

    write_app_config(
        home.path(),
        r#"{"model":"app/model","plan_model":["plan/app-primary","plan/app-fallback"]}"#,
    );
    write_model_workflow(project.path(), None);
    std::fs::remove_file(&marker).unwrap_or_else(|error| panic!("clear model marker: {error}"));
    let mut planning = cruise(home.path(), project.path());
    install_model_recorder(&mut planning, home.path(), &marker);
    let plan = planning
        .args([
            "plan",
            "--no-interactive-planning",
            "--config",
            "workflow.yaml",
            "create a plan",
        ])
        .stdin(Stdio::null())
        .output()
        .unwrap_or_else(|error| panic!("run model planning: {error}"));
    assert!(plan.status.success(), "{}", text(&plan));
    assert_eq!(recorded_models(), ["plan/app-primary"]);
}

#[cfg(unix)]
#[test]
fn app_config_model_only_json_exec_selects_the_primary() {
    let home = TempDir::new().unwrap_or_else(|error| panic!("tempdir: {error}"));
    let project = TempDir::new().unwrap_or_else(|error| panic!("tempdir: {error}"));
    cruise::test_support::init_git_repo(project.path());
    let marker = home.path().join("selected-model");
    write_model_workflow(project.path(), None);
    write_app_config(home.path(), r#"{"model":["app/primary","app/fallback"]}"#);

    let mut command = cruise(home.path(), project.path());
    install_model_recorder(&mut command, home.path(), &marker);
    let output = command
        .args(["exec", "--config", "workflow.yaml"])
        .output()
        .unwrap_or_else(|error| panic!("run model-only config exec: {error}"));

    assert!(output.status.success(), "{}", text(&output));
    assert_eq!(
        std::fs::read_to_string(marker)
            .unwrap_or_else(|error| panic!("read selected model: {error}")),
        "app/primary\nstep/model\n"
    );
}

#[test]
fn removed_builtin_names_are_rejected_by_cli() {
    let home = TempDir::new().unwrap_or_else(|e| panic!("tempdir: {e}"));
    let project = TempDir::new().unwrap_or_else(|e| panic!("tempdir: {e}"));
    for name in ["default", "simple", "review"] {
        let output = cruise(home.path(), project.path())
            .args(["workflow", "eject", name, "--to", "user"])
            .output()
            .unwrap_or_else(|e| panic!("run cruise: {e}"));
        let terminal = text(&output);
        assert!(!output.status.success(), "{name} unexpectedly ejected");
        assert!(
            terminal.contains("unknown built-in workflow"),
            "{name}: {terminal}"
        );
    }
}

#[cfg(unix)]
fn builtin_wait_ci_command(name: &str) -> String {
    builtin_wait_ci_command_for_url(name, "https://github.com/owner/repo/pull/42")
}

#[cfg(unix)]
fn builtin_wait_ci_command_for_url(name: &str, pr_url: &str) -> String {
    let workflow = cruise::builtin_workflows::find_builtin(name)
        .unwrap_or_else(|| panic!("missing builtin workflow {name}"));
    let source_dir = TempDir::new().unwrap_or_else(|error| panic!("tempdir: {error}"));
    let config = cruise::resolver::resolve_workflow_config(
        workflow.yaml,
        &cruise::resolver::ConfigSource::NamedBuiltin(workflow.name),
        source_dir.path(),
        None,
    )
    .unwrap_or_else(|error| panic!("load builtin workflow {name}: {error}"));
    let command = config
        .after_pr
        .get("follow-up/wait-ci")
        .and_then(|step| step.command.as_ref())
        .unwrap_or_else(|| panic!("{name} has no wait-ci command"));
    let mut variables = cruise::variable::VariableStore::new(String::new());
    variables.set_named_value("pr.number", "42".to_owned());
    variables.set_named_value("pr.url", pr_url.to_owned());
    // Route internal calls to the PATH stub instead of this test binary.
    variables
        .resolve(
            &command
                .as_slice()
                .join("\n")
                .replace("{cruise.bin}", "cruise"),
        )
        .unwrap_or_else(|error| panic!("resolve {name} wait-ci command: {error}"))
}

#[cfg(unix)]
fn wait_ci_marker(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr)
        .lines()
        .find(|line| line.starts_with("CRUISE_CI_DIAGNOSTIC_V4 "))
        .unwrap_or_else(|| panic!("missing wait-ci diagnostic marker: {}", text(output)))
        .to_owned()
}
#[cfg(unix)]
fn wait_ci_reason(output: &Output) -> String {
    let marker = wait_ci_marker(output);
    marker
        .split(' ')
        .nth(2)
        .unwrap_or_else(|| panic!("missing diagnostic reason in marker: {marker}"))
        .to_owned()
}
#[cfg(unix)]
fn wait_ci_payload(output: &Output) -> serde_json::Value {
    let marker = wait_ci_marker(output);
    let json = marker
        .splitn(8, ' ')
        .nth(7)
        .unwrap_or_else(|| panic!("missing V4 payload in marker: {marker}"));
    serde_json::from_str(json).unwrap_or_else(|error| panic!("invalid V4 payload: {error}"))
}

#[cfg(unix)]
fn install_wait_ci_internal_stub(bin: &Path, root: &Path) -> (PathBuf, PathBuf) {
    let calls = root.join("wait-ci-internal-calls");
    let capture = root.join("wait-ci-capture.json");
    cruise::test_support::write_executable_script(
        &bin.join("cruise"),
        r#"#!/bin/sh
case "$1:$2" in
  internal:clear-ci-followup)
    printf 'clear\n' >> "$WAIT_CI_INTERNAL_CALLS"
    exit 0 ;;
  internal:capture-ci-followup)
    printf 'capture\n' >> "$WAIT_CI_INTERNAL_CALLS"
    cat > "$WAIT_CI_CAPTURE"
    exit $? ;;
  internal:premise-ci-passed)
    printf 'premise-ci-passed\n' >> "$WAIT_CI_INTERNAL_CALLS"
    exit 0 ;;
  *) printf 'unexpected fake cruise command: %s\n' "$*" >&2; exit 97 ;;
esac
"#,
    );
    (calls, capture)
}

#[cfg(unix)]
fn assert_wait_ci_internal_calls(output: &Output, calls: &Path, capture: &Path) {
    let calls = std::fs::read_to_string(calls)
        .unwrap_or_else(|error| panic!("read fake cruise calls: {error}"));
    let stderr = String::from_utf8_lossy(&output.stderr);
    let marker = stderr
        .lines()
        .find(|line| line.starts_with("CRUISE_CI_DIAGNOSTIC_V4 "));
    let expected_capture = marker.is_some_and(|line| line.split(' ').nth(2) == Some("ci_failed"));
    // A confirmed green head resets the premise counts for CI checks.
    let stdout = String::from_utf8_lossy(&output.stdout);
    let passed = stdout.contains("GitHub CI passed for HEAD")
        || stdout.contains("GitHub confirmed no CI checks or Actions workflows for HEAD");
    assert_eq!(
        calls.lines().collect::<Vec<_>>(),
        if expected_capture {
            vec!["clear", "capture"]
        } else if passed {
            vec!["clear", "premise-ci-passed"]
        } else {
            vec!["clear"]
        },
        "wait-ci internal command calls: {}",
        text(output)
    );
    if marker.is_some() {
        let status = if expected_capture { 75 } else { 1 };
        assert_eq!(output.status.code(), Some(status), "{}", text(output));
    }
    if expected_capture {
        let captured: serde_json::Value = serde_json::from_slice(
            &std::fs::read(capture)
                .unwrap_or_else(|error| panic!("read captured CI evidence: {error}")),
        )
        .unwrap_or_else(|error| panic!("decode captured CI evidence: {error}"));
        let marker = marker.unwrap_or_else(|| panic!("expected CI failure diagnostic marker"));
        assert_eq!(
            captured["provider"],
            marker
                .split(' ')
                .nth(1)
                .unwrap_or_else(|| panic!("missing provider: {marker}"))
        );
        assert_eq!(captured["payload"], wait_ci_payload(output));
    } else {
        assert!(
            !capture.exists(),
            "unexpected CI follow-up evidence capture"
        );
    }
}

#[cfg(unix)]
fn run_gitlab_wait_ci_command(
    command: &str,
    status_response: &str,
    status_exit: i32,
    status_stderr: &str,
) -> Output {
    run_gitlab_wait_ci_command_with_details(
        command,
        status_response,
        status_response,
        status_exit,
        status_stderr,
    )
}

#[cfg(unix)]
fn run_gitlab_wait_ci_command_with_details(
    command: &str,
    status_response: &str,
    details_response: &str,
    status_exit: i32,
    status_stderr: &str,
) -> Output {
    let root = TempDir::new().unwrap_or_else(|error| panic!("tempdir: {error}"));
    let repo = root.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap_or_else(|error| panic!("create repo: {error}"));
    cruise::test_support::init_git_repo(&repo);
    let bin = root.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap_or_else(|error| panic!("create fake bin: {error}"));
    let (internal_calls, ci_capture) = install_wait_ci_internal_stub(&bin, root.path());
    let get_count = root.path().join("glab-details-count");
    std::fs::write(&get_count, "0\n")
        .unwrap_or_else(|error| panic!("initialize glab detail count: {error}"));
    let date_count = root.path().join("date-count");
    cruise::test_support::write_executable_script(&bin.join("glab"), FAKE_GLAB_SCRIPT);
    cruise::test_support::write_executable_script(&bin.join("sleep"), "#!/bin/sh\nexit 0\n");
    cruise::test_support::write_executable_script(
        &bin.join("date"),
        r#"#!/bin/sh
count=$(cat "$WAIT_CI_DATE_COUNT" 2>/dev/null || printf 0)
count=$((count + 1))
printf '%s\n' "$count" > "$WAIT_CI_DATE_COUNT"
if [ "$count" -eq 1 ]; then
  printf '100\n'
elif [ "$count" -eq 2 ]; then
  printf '105\n'
else
  printf '100000\n'
fi
"#,
    );
    let mut paths = vec![bin];
    paths.extend(std::env::split_paths(
        &std::env::var_os("PATH").unwrap_or_default(),
    ));
    let path = std::env::join_paths(paths)
        .unwrap_or_else(|error| panic!("join fake command PATH: {error}"));
    let output = Command::new("sh")
        .arg("-c")
        .arg(command)
        .current_dir(repo)
        .env("PATH", path)
        .env("WAIT_CI_STATUS_RESPONSE", status_response)
        .env("WAIT_CI_DETAILS_RESPONSE", details_response)
        .env("WAIT_CI_STATUS_EXIT", status_exit.to_string())
        .env("WAIT_CI_STATUS_STDERR", status_stderr)
        .env("WAIT_CI_STATUS_CALLS", &get_count)
        .env("WAIT_CI_DATE_COUNT", &date_count)
        .env("WAIT_CI_INTERNAL_CALLS", &internal_calls)
        .env("WAIT_CI_CAPTURE", &ci_capture)
        .output()
        .unwrap_or_else(|error| panic!("run builtin GitLab wait-ci command: {error}"));
    let calls = std::fs::read_to_string(get_count)
        .unwrap_or_else(|error| panic!("read fake glab get count: {error}"));
    let expects_failed = serde_json::from_str::<serde_json::Value>(status_response)
        .is_ok_and(|value| value["status"] == "failed");
    let expected_detail_calls = if status_exit == 0 && expects_failed {
        "1"
    } else {
        "0"
    };
    assert_eq!(
        calls.trim(),
        expected_detail_calls,
        "failed-job details should be fetched once"
    );
    assert_wait_ci_internal_calls(&output, &internal_calls, &ci_capture);
    output
}

#[cfg(unix)]
const FAKE_GLAB_SCRIPT: &str = r#"#!/bin/sh
case "$1:$2" in
  ci:get) ;;
  *) printf 'unexpected fake glab call: %s\n' "$*" >&2; exit 91 ;;
esac
response=$WAIT_CI_STATUS_RESPONSE
case "$*" in
  *--with-job-details*)
    case "$*" in
      *--status=failed*) ;;
      *) printf 'failed-job details were not requested correctly: %s\n' "$*" >&2; exit 92 ;;
    esac
    count=$(cat "$WAIT_CI_STATUS_CALLS" 2>/dev/null || printf 0)
    count=$((count + 1))
    printf '%s\n' "$count" > "$WAIT_CI_STATUS_CALLS"
    response=$WAIT_CI_DETAILS_RESPONSE ;;
esac
if [ -n "${WAIT_CI_STATUS_STDERR-}" ]; then
  printf '%s\n' "$WAIT_CI_STATUS_STDERR" >&2
fi
printf '%s\n' "$response"
exit "$WAIT_CI_STATUS_EXIT"
"#;

#[cfg(unix)]
const FAKE_GH_SCRIPT: &str = r#"#!/bin/sh
if [ "$1" = repo ]; then
  printf '123/true\n'
  exit 0
fi
if [ "$1" != api ] || [ "$2" != graphql ]; then
  printf 'unexpected fake gh call: %s\n' "$*" >&2
  exit 91
fi
for arg in "$@"; do
  case "$arg" in
    query=*)
      opens=$(printf '%s' "${arg#query=}" | tr -cd '{' | wc -c)
      closes=$(printf '%s' "${arg#query=}" | tr -cd '}' | wc -c)
      if [ "$opens" -ne "$closes" ]; then
        printf 'gh: GraphQL query has unbalanced braces (%s open, %s close)\n' "$opens" "$closes" >&2
        exit 1
      fi ;;
  esac
done
case " $* " in
  *" head=$WAIT_CI_EXPECTED_HEAD "*) ;;
  *) printf 'GraphQL request was not pinned to local HEAD: %s\n' "$*" >&2; exit 92 ;;
esac
case " $* " in
  *" number=42 "*) ;;
  *) printf 'GraphQL request did not identify PR 42: %s\n' "$*" >&2; exit 93 ;;
esac
case "$*" in
  *'pullRequest(number:$number)'*'object(oid:$head)'*statusCheckRollup*|\
  *'pullRequest(number:$number)'*'object(oid:$head)'*checkSuites*) ;;
  *) printf 'GraphQL request did not correlate the PR head with its commit CI data: %s\n' "$*" >&2; exit 94 ;;
esac
typed_owner=false
typed_name=false
typed_head=false
typed_number=false
typed_after=
previous=
for arg in "$@"; do
  case "$previous:$arg" in
    -F:owner=123)
      printf '{"errors":[{"message":"owner was coerced to a number"}]}\n'
      exit 0 ;;
    -F:head=*)
      printf '{"errors":[{"message":"head was passed using typed field coercion"}]}\n'
      exit 0 ;;
    -F:name=true)
      printf '{"errors":[{"message":"name was coerced to a boolean"}]}\n'
      exit 0 ;;
    -F:number=42) typed_number=true ;;
    -f:number=42)
      printf '{"errors":[{"message":"number was passed as a raw string"}]}\n'
      exit 0 ;;
    -f:owner=123) typed_owner=true ;;
    -f:name=true) typed_name=true ;;
    -f:head=$WAIT_CI_EXPECTED_HEAD) typed_head=true ;;
    -f:after=*) typed_after=${arg#after=} ;;
  esac
  previous=$arg
done
if [ "$typed_owner" != true ] || [ "$typed_name" != true ] || [ "$typed_head" != true ] || [ "$typed_number" != true ]; then
  printf '{"errors":[{"message":"owner/name/head were not passed as strings or number was not typed"}]}\n'
  exit 0
fi
detail_count=0
query_kind=unknown
case "$*" in
  *'contexts(first:100,after:$after)'*)
    query_kind=details ;;
  *'checkSuites(first:100,after:$after)'*)
    query_kind=suites ;;
  *'contexts(first:1)'*)
    query_kind=summary ;;
  *) printf 'GraphQL request did not query a supported wait-ci connection: %s\n' "$*" >&2; exit 98 ;;
esac
if [ "$query_kind" = details ] || [ "$query_kind" = suites ]; then
  detail_count=$(cat "$WAIT_CI_GH_DETAIL_COUNT" 2>/dev/null || printf 0)
  detail_count=$((detail_count + 1))
  printf '%s\n' "$detail_count" > "$WAIT_CI_GH_DETAIL_COUNT"
  if [ -n "$typed_after" ] && [ "$typed_after" != "$WAIT_CI_GH_EXPECTED_CURSOR" ]; then
    printf 'GitHub details pagination did not advance its cursor: %s\n' "$*" >&2
    exit 97
  fi
fi
if [ "$detail_count" -gt 0 ]; then
  case "$*" in
    *'databaseId status conclusion'*|*'status conclusion workflowRun'*) ;;
    *) printf 'GitHub details query omitted workflow-run fields: %s\n' "$*" >&2; exit 99 ;;
  esac
fi
count=$(cat "$WAIT_CI_GH_COUNT" 2>/dev/null || printf 0)
count=$((count + 1))
printf '%s\n' "$count" > "$WAIT_CI_GH_COUNT"
if [ "${WAIT_CI_GH_DETAIL_FAILURE-0}" = 1 ] && [ "$query_kind" = details ]; then
  printf 'fake GitHub details response failed\n' >&2
  exit 95
fi
if [ "${WAIT_CI_GH_API_FAILURE-0}" = 1 ] || [ "$count" -le "${WAIT_CI_GH_TRANSIENT_FAILURES-0}" ]; then
  case "${WAIT_CI_GH_API_ERROR_KIND-}" in
    http) printf 'HTTP 502: Bad Gateway (https://api.github.com/graphql)\n' >&2 ;;
    auth) printf 'HTTP 401: Bad credentials (https://api.github.com/graphql)\n' >&2 ;;
    *) printf 'fake GitHub API failure\n' >&2 ;;
  esac
  exit 95
fi
response="$WAIT_CI_RESPONSES/$count.json"
if [ ! -f "$response" ]; then
  printf 'no fake GitHub response for request %s\n' "$count" >&2
  exit 94
fi
# GraphQL returns only requested fields, even when the fixture has more data.
case "$*" in
  *mergeable*) cat "$response" ;;
  *) jq 'del(.data.repository.pullRequest.mergeable, .data.repository.pullRequest.mergeStateStatus)' "$response" ;;
esac
"#;

#[cfg(unix)]
struct GithubWaitCiFixture {
    _root: TempDir,
    repo: PathBuf,
    bin: PathBuf,
    responses: PathBuf,
    gh_count: PathBuf,
    gh_detail_count: PathBuf,
    date_count: PathBuf,
    internal_calls: PathBuf,
    ci_capture: PathBuf,
    head: String,
}

#[cfg(unix)]
impl GithubWaitCiFixture {
    fn new() -> Self {
        let root = TempDir::new().unwrap_or_else(|error| panic!("tempdir: {error}"));
        let repo = root.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap_or_else(|error| panic!("create repo: {error}"));
        cruise::test_support::init_git_repo(&repo);
        let head_output = Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(&repo)
            .output()
            .unwrap_or_else(|error| panic!("read test HEAD: {error}"));
        assert!(head_output.status.success(), "read test HEAD failed");
        let head = String::from_utf8(head_output.stdout)
            .unwrap_or_else(|error| panic!("HEAD is not UTF-8: {error}"))
            .trim()
            .to_owned();

        let bin = root.path().join("bin");
        let responses = root.path().join("responses");
        std::fs::create_dir_all(&bin).unwrap_or_else(|error| panic!("create fake bin: {error}"));
        std::fs::create_dir_all(&responses)
            .unwrap_or_else(|error| panic!("create fake responses: {error}"));
        let (internal_calls, ci_capture) = install_wait_ci_internal_stub(&bin, root.path());
        let gh_count = root.path().join("gh-count");
        let gh_detail_count = root.path().join("gh-detail-count");
        let date_count = root.path().join("date-count");
        cruise::test_support::write_executable_script(&bin.join("gh"), FAKE_GH_SCRIPT);
        cruise::test_support::write_executable_script(
            &bin.join("date"),
            r#"#!/bin/sh
count=$(cat "$WAIT_CI_DATE_COUNT" 2>/dev/null || printf 0)
count=$((count + 1))
printf '%s\n' "$count" > "$WAIT_CI_DATE_COUNT"
if [ "${WAIT_CI_TIMEOUT-0}" = 1 ] && [ "$count" -gt 1 ]; then
  printf '100000\n'
elif [ "$count" -eq 1 ]; then
  printf '100\n'
elif [ "$count" -eq 2 ]; then
  printf '105\n'
else
  printf '1101\n'
fi
"#,
        );
        cruise::test_support::write_executable_script(&bin.join("sleep"), "#!/bin/sh\nexit 0\n");
        Self {
            _root: root,
            repo,
            bin,
            gh_count,
            gh_detail_count,
            responses,
            date_count,
            internal_calls,
            ci_capture,
            head,
        }
    }

    fn run(&self, command: &str, responses: &[serde_json::Value], timeout: bool) -> Output {
        self.run_with_api_error(command, responses, timeout, "none")
    }

    fn run_api_error(&self, command: &str) -> Output {
        self.run_with_api_error(command, &[], false, "http")
    }

    fn run_network_error(&self, command: &str) -> Output {
        self.run_with_api_error(command, &[], false, "network")
    }

    fn run_detail_error(&self, command: &str, responses: &[serde_json::Value]) -> Output {
        self.run_with_api_error(command, responses, false, "detail")
    }

    /// The first summary query fails with a network error; later ones use `responses`.
    fn run_transient_then(&self, command: &str, responses: &[serde_json::Value]) -> Output {
        self.run_fixture(command, responses, false, "network", 1)
    }

    fn run_with_api_error(
        &self,
        command: &str,
        responses: &[serde_json::Value],
        timeout: bool,
        api_error: &str,
    ) -> Output {
        self.run_fixture(command, responses, timeout, api_error, 0)
    }

    fn run_fixture(
        &self,
        command: &str,
        responses: &[serde_json::Value],
        timeout: bool,
        api_error: &str,
        transient_failures: usize,
    ) -> Output {
        let _ = std::fs::remove_file(&self.gh_count);
        let _ = std::fs::remove_file(&self.gh_detail_count);
        let _ = std::fs::remove_file(&self.date_count);
        let _ = std::fs::remove_file(&self.internal_calls);
        let _ = std::fs::remove_file(&self.ci_capture);
        for (index, response) in responses.iter().enumerate() {
            let bytes = serde_json::to_vec(response)
                .unwrap_or_else(|error| panic!("serialize fake GitHub response: {error}"));
            std::fs::write(self.responses.join(format!("{}.json", index + 1)), bytes)
                .unwrap_or_else(|error| panic!("write fake GitHub response: {error}"));
        }
        let mut paths = vec![self.bin.clone()];
        paths.extend(std::env::split_paths(
            &std::env::var_os("PATH").unwrap_or_default(),
        ));
        let path = std::env::join_paths(paths)
            .unwrap_or_else(|error| panic!("join fake command PATH: {error}"));
        let output = Command::new("sh")
            .arg("-c")
            .arg(command)
            .current_dir(&self.repo)
            .env("PATH", path)
            .env("WAIT_CI_EXPECTED_HEAD", &self.head)
            .env("WAIT_CI_GH_COUNT", &self.gh_count)
            .env("WAIT_CI_GH_DETAIL_COUNT", &self.gh_detail_count)
            .env("WAIT_CI_GH_EXPECTED_CURSOR", "page-1")
            .env("WAIT_CI_DATE_COUNT", &self.date_count)
            .env("WAIT_CI_RESPONSES", &self.responses)
            .env("WAIT_CI_INTERNAL_CALLS", &self.internal_calls)
            .env("WAIT_CI_CAPTURE", &self.ci_capture)
            .env("WAIT_CI_TIMEOUT", if timeout { "1" } else { "0" })
            .env(
                "WAIT_CI_GH_API_FAILURE",
                if transient_failures == 0 && matches!(api_error, "http" | "network" | "auth") {
                    "1"
                } else {
                    "0"
                },
            )
            .env(
                "WAIT_CI_GH_DETAIL_FAILURE",
                if api_error == "detail" { "1" } else { "0" },
            )
            .env("WAIT_CI_GH_API_ERROR_KIND", api_error)
            .env(
                "WAIT_CI_GH_TRANSIENT_FAILURES",
                transient_failures.to_string(),
            )
            .output()
            .unwrap_or_else(|error| panic!("run builtin wait-ci command: {error}"));
        assert_wait_ci_internal_calls(&output, &self.internal_calls, &self.ci_capture);
        output
    }

    fn gh_calls(&self) -> usize {
        std::fs::read_to_string(&self.gh_count)
            .unwrap_or_else(|error| panic!("read fake gh call count: {error}"))
            .trim()
            .parse()
            .unwrap_or_else(|error| panic!("parse fake gh call count: {error}"))
    }
    fn date_calls(&self) -> usize {
        std::fs::read_to_string(&self.date_count)
            .unwrap_or_else(|error| panic!("read fake date call count: {error}"))
            .trim()
            .parse()
            .unwrap_or_else(|error| panic!("parse fake date call count: {error}"))
    }
}

#[cfg(unix)]
fn github_ci_response(
    pr_head: &str,
    rollup_head: &str,
    state: Option<&str>,
    check_count: usize,
) -> serde_json::Value {
    let rollup = state.map_or(serde_json::Value::Null, |state| {
        serde_json::json!({
            "state": state,
            "contexts": {"totalCount": check_count}
        })
    });
    serde_json::json!({
        "data": {
            "repository": {
                "pullRequest": {"headRefOid": pr_head, "mergeable": "MERGEABLE", "mergeStateStatus": "CLEAN"},
                "object": {
                    "oid": rollup_head,
                    "statusCheckRollup": rollup
                }
            }
        }
    })
}

#[cfg(unix)]
fn github_ci_mergeability(
    mut response: serde_json::Value,
    mergeable: &str,
    state: &str,
) -> serde_json::Value {
    response["data"]["repository"]["pullRequest"]["mergeable"] = mergeable.into();
    response["data"]["repository"]["pullRequest"]["mergeStateStatus"] = state.into();
    response
}

#[cfg(unix)]
#[test]
fn builtin_github_wait_ci_current_head_conflict_exits_before_waiting() {
    let fixture = GithubWaitCiFixture::new();
    let response = github_ci_mergeability(
        github_ci_response(&fixture.head, &fixture.head, None, 0),
        "CONFLICTING",
        "DIRTY",
    );
    let output = fixture.run(&builtin_wait_ci_command("tdd"), &[response], true);
    let terminal = text(&output);
    assert!(output.status.success(), "{terminal}");
    assert_eq!(fixture.gh_calls(), 1, "{terminal}");
    assert_eq!(fixture.date_calls(), 1, "reached the deadline: {terminal}");
    assert!(
        !fixture.gh_detail_count.exists(),
        "unexpected detail query: {terminal}"
    );
    let message = terminal.to_lowercase();
    assert!(
        message.contains("conflict") && message.contains("pull_request"),
        "{terminal}"
    );
}

#[cfg(unix)]
#[test]
fn builtin_github_wait_ci_conflict_preserves_failure_and_validation() {
    let command = builtin_wait_ci_command("tdd");
    let fixture = GithubWaitCiFixture::new();
    let response = github_ci_mergeability(
        github_ci_response(&fixture.head, &fixture.head, Some("FAILURE"), 1),
        "CONFLICTING",
        "DIRTY",
    );
    let output = fixture.run(
        &command,
        &[
            response,
            github_completed_suite_response(&fixture.head, Some("FAILURE")),
            github_ci_details_response(&fixture.head, &fixture.head, &[], 0, false, None),
        ],
        false,
    );
    assert!(!output.status.success(), "{}", text(&output));
    assert_eq!(wait_ci_reason(&output), "ci_failed", "{}", text(&output));

    for (field, reason) in [
        ("object", "rollup_head_missing"),
        ("statusCheckRollup", "malformed_rollup"),
        ("state", "invalid_ci_state"),
    ] {
        let fixture = GithubWaitCiFixture::new();
        let mut response = github_ci_mergeability(
            github_ci_response(&fixture.head, &fixture.head, Some("PENDING"), 1),
            "CONFLICTING",
            "DIRTY",
        );
        match field {
            "object" => response["data"]["repository"]["object"] = serde_json::Value::Null,
            "statusCheckRollup" => {
                response["data"]["repository"]["object"]
                    .as_object_mut()
                    .unwrap_or_else(|| panic!("fixture commit must be an object"))
                    .remove(field);
            }
            _ => {
                response["data"]["repository"]["object"]["statusCheckRollup"]
                    .as_object_mut()
                    .unwrap_or_else(|| panic!("fixture rollup must be an object"))
                    .remove(field);
            }
        }
        let output = fixture.run(&command, &[response], false);
        assert!(!output.status.success(), "{}", text(&output));
        assert_eq!(wait_ci_reason(&output), reason, "{}", text(&output));
    }
}

#[cfg(unix)]
#[test]
fn builtin_github_wait_ci_stale_head_conflict_waits_for_head_propagation() {
    let fixture = GithubWaitCiFixture::new();
    let stale = "2222222222222222222222222222222222222222";
    let response = github_ci_mergeability(
        github_ci_response(stale, &fixture.head, None, 0),
        "CONFLICTING",
        "DIRTY",
    );
    let output = fixture.run(
        &builtin_wait_ci_command("tdd"),
        &[response.clone(), response],
        false,
    );
    let terminal = text(&output);
    assert!(!output.status.success(), "{terminal}");
    assert_eq!(wait_ci_reason(&output), "head_mismatch", "{terminal}");
    assert_eq!(fixture.gh_calls(), 2, "{terminal}");
    assert!(!terminal.contains("pull_request"), "{terminal}");
}

#[cfg(unix)]
#[test]
fn builtin_github_wait_ci_unknown_mergeability_waits_until_deadline() {
    let fixture = GithubWaitCiFixture::new();
    let response = github_ci_mergeability(
        github_ci_response(&fixture.head, &fixture.head, None, 0),
        "UNKNOWN",
        "UNKNOWN",
    );
    let suites = github_ci_suites_response(&fixture.head, &fixture.head, &[], 0, false, None);
    let output = fixture.run(&builtin_wait_ci_command("tdd"), &[response, suites], true);
    let terminal = text(&output);
    assert!(output.status.success(), "{terminal}");
    assert_eq!(fixture.gh_calls(), 2, "{terminal}");
    assert!(
        fixture.date_calls() >= 2,
        "did not wait for deadline: {terminal}"
    );
    assert!(
        terminal.contains("deadline") && terminal.contains("no code failure"),
        "{terminal}"
    );
    assert!(!terminal.contains("pull_request"), "{terminal}");
}

#[cfg(unix)]
fn github_ci_details_response(
    pr_head: &str,
    rollup_head: &str,
    nodes: &[serde_json::Value],
    total_count: usize,
    has_next_page: bool,
    end_cursor: Option<&str>,
) -> serde_json::Value {
    let check_suites = nodes
        .iter()
        .filter_map(|node| node.get("checkSuite"))
        .map(|suite| {
            serde_json::json!({
                "status":suite.get("status").cloned().unwrap_or(serde_json::Value::Null),
                "conclusion":suite.get("conclusion").cloned().unwrap_or(serde_json::Value::Null),
                "workflowRun":suite.get("workflowRun").cloned().unwrap_or(serde_json::Value::Null)
            })
        })
        .collect::<Vec<_>>();
    serde_json::json!({
        "data": {
            "repository": {
                "pullRequest": {"headRefOid": pr_head},
                "object": {
                    "oid": rollup_head,
                    "statusCheckRollup": {
                        "contexts": {
                            "totalCount": total_count,
                            "pageInfo": {"hasNextPage": has_next_page, "endCursor": end_cursor},
                            "nodes": nodes
                        }
                    },
                    "checkSuites": {
                        "totalCount": check_suites.len(),
                        "pageInfo": {"hasNextPage": false, "endCursor": null},
                        "nodes": check_suites
                    }
                }
            }
        }
    })
}

#[cfg(unix)]
fn github_ci_suites_response(
    pr_head: &str,
    rollup_head: &str,
    suites: &[serde_json::Value],
    total_count: usize,
    has_next_page: bool,
    end_cursor: Option<&str>,
) -> serde_json::Value {
    serde_json::json!({
        "data": {
            "repository": {
                "pullRequest": {"headRefOid": pr_head},
                "object": {
                    "oid": rollup_head,
                    "checkSuites": {
                        "totalCount": total_count,
                        "pageInfo": {"hasNextPage": has_next_page, "endCursor": end_cursor},
                        "nodes": suites
                    }
                }
            }
        }
    })
}

#[cfg(unix)]
fn github_workflow_run_suite(status: &str, conclusion: Option<&str>) -> serde_json::Value {
    serde_json::json!({
        "status":status,
        "conclusion":conclusion,
        "workflowRun":{"databaseId":901}
    })
}
#[cfg(unix)]
fn github_completed_suite_response(head: &str, conclusion: Option<&str>) -> serde_json::Value {
    let suite = github_workflow_run_suite("COMPLETED", conclusion);
    github_ci_suites_response(head, head, std::slice::from_ref(&suite), 1, false, None)
}

#[cfg(unix)]
fn github_workflow_run_check(status: &str, conclusion: Option<&str>) -> serde_json::Value {
    let check_status = match status {
        "QUEUED" | "IN_PROGRESS" => status,
        _ => "COMPLETED",
    };
    let check_conclusion = if status == "COMPLETED" {
        conclusion
    } else {
        None
    };
    serde_json::json!({
        "__typename":"CheckRun",
        "name":"build",
        "status":check_status,
        "conclusion":check_conclusion,
        "detailsUrl":"https://github.com/123/true/actions/runs/901/job/902",
        "checkSuite":{
            "status":status,
            "conclusion":conclusion,
            "workflowRun":{"databaseId":901}
        }
    })
}

#[cfg(unix)]
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one matrix covers every GitHub wait-ci diagnostic outcome"
)]
fn builtin_github_wait_ci_pins_local_head_and_waits_for_registered_checks() {
    let old_head = "1111111111111111111111111111111111111111";
    for workflow in cruise::builtin_workflows::BUILTIN_WORKFLOWS
        .iter()
        .filter(|workflow| {
            !matches!(
                workflow.name,
                "pr-review-fix" | "refactor" | "add-tests" | "add-formal-specs" | "security"
            )
        })
    {
        let fixture = GithubWaitCiFixture::new();
        let command = builtin_wait_ci_command(workflow.name);
        let no_suites =
            github_ci_suites_response(&fixture.head, &fixture.head, &[], 0, false, None);
        let output = fixture.run(
            &command,
            &[
                github_ci_response(&fixture.head, old_head, Some("SUCCESS"), 1),
                github_ci_mergeability(
                    github_ci_response(&fixture.head, &fixture.head, None, 0),
                    "MERGEABLE",
                    "UNSTABLE",
                ),
                no_suites.clone(),
                github_ci_mergeability(
                    github_ci_response(&fixture.head, &fixture.head, Some("SUCCESS"), 0),
                    "MERGEABLE",
                    "UNSTABLE",
                ),
                no_suites,
                github_ci_response(&fixture.head, &fixture.head, Some("PENDING"), 1),
                github_ci_response(&fixture.head, &fixture.head, Some("SUCCESS"), 1),
                github_ci_details_response(
                    &fixture.head,
                    &fixture.head,
                    &[github_workflow_run_check("COMPLETED", Some("SUCCESS"))],
                    1,
                    false,
                    None,
                ),
                github_ci_response(&fixture.head, &fixture.head, Some("SUCCESS"), 1),
                github_ci_details_response(
                    &fixture.head,
                    &fixture.head,
                    &[github_workflow_run_check("COMPLETED", Some("SUCCESS"))],
                    1,
                    false,
                    None,
                ),
            ],
            false,
        );
        let terminal = text(&output);
        assert!(output.status.success(), "{}: {terminal}", workflow.name);
        assert_eq!(fixture.gh_calls(), 10, "{}", workflow.name);
    }

    let command = builtin_wait_ci_command("tdd");
    let mut failure_nodes = (0..12)
        .map(|index| {
            serde_json::json!({
                "__typename":"CheckRun",
                "name":format!("successful-job-{index}"),
                "status":"COMPLETED",
                "conclusion":"SUCCESS",
                "detailsUrl":format!("https://github.com/123/true/actions/runs/111/job/{}", 300 + index),
                "checkSuite":{"status":"COMPLETED","conclusion":"FAILURE","workflowRun":{"databaseId":111}}
            })
        })
        .collect::<Vec<_>>();
    failure_nodes.extend([
        serde_json::json!({"__typename":"CheckRun","name":"passing","status":"COMPLETED","conclusion":"SUCCESS"}),
        serde_json::json!({"__typename":"CheckRun","name":"unit-tests","status":"COMPLETED","conclusion":"FAILURE","detailsUrl":"https://user:password@github.com/123/true/actions/runs/111/job/222?access_token=secret#private","checkSuite":{"status":"COMPLETED","conclusion":"FAILURE","workflowRun":{"databaseId":111}}}),
        serde_json::json!({"__typename":"StatusContext","context":"lint","state":"ERROR","targetUrl":"https://user:password@ci.example/check?token=secret#private"}),
        serde_json::json!({"__typename":"CheckRun","name":"deploy","status":"COMPLETED","conclusion":"CANCELLED","detailsUrl":"https://github.com/123/true/actions/runs/333/job/444","checkSuite":{"status":"COMPLETED","conclusion":"FAILURE","workflowRun":{"databaseId":333}}}),
        serde_json::json!({"__typename":"CheckRun","name":"running","status":"IN_PROGRESS","conclusion":null}),
    ]);
    let fixture = GithubWaitCiFixture::new();
    let output = fixture.run(
        &command,
        &[
            github_ci_response(
                &fixture.head,
                &fixture.head,
                Some("FAILURE"),
                failure_nodes.len(),
            ),
            github_completed_suite_response(&fixture.head, Some("FAILURE")),
            github_ci_details_response(
                &fixture.head,
                &fixture.head,
                &failure_nodes,
                failure_nodes.len(),
                false,
                None,
            ),
        ],
        false,
    );
    let terminal = text(&output);
    assert!(!output.status.success(), "{terminal}");
    let payload = wait_ci_payload(&output);
    assert_eq!(
        payload["checks"],
        serde_json::json!([
            {"name":"unit-tests","state":"FAILURE","run_id":"111","job_id":"222","url":"https://github.com/123/true/actions/runs/111/job/222"},
            {"name":"lint","state":"ERROR","url":"https://ci.example/check"},
            {"name":"deploy","state":"CANCELLED","run_id":"333","job_id":"444","url":"https://github.com/123/true/actions/runs/333/job/444"}
        ])
    );
    assert_eq!(payload["truncated"], true);
    assert_eq!(wait_ci_reason(&output), "ci_failed");
    assert!(!String::from_utf8_lossy(&output.stderr).contains("password"));
    assert!(!String::from_utf8_lossy(&output.stderr).contains("secret"));
    assert_eq!(fixture.gh_calls(), 3);
    let fixture = GithubWaitCiFixture::new();
    let oversized_url = format!("https://ci.example/{}", "a".repeat(1100));
    let mismatched_refs = [
        serde_json::json!({"__typename":"CheckRun","name":"mismatched-run","status":"COMPLETED","conclusion":"FAILURE","detailsUrl":"https://github.com/123/true/actions/runs/888/job/999?token=secret","checkSuite":{"workflowRun":{"databaseId":777}}}),
        serde_json::json!({"__typename":"CheckRun","name":"invalid-url","status":"COMPLETED","conclusion":"FAILURE","detailsUrl":"javascript:private","checkSuite":{"workflowRun":{"databaseId":778}}}),
        serde_json::json!({"__typename":"CheckRun","name":"invalid-run-id","status":"COMPLETED","conclusion":"FAILURE","detailsUrl":"https://ci.example/check","checkSuite":{"workflowRun":{"databaseId":0}}}),
        serde_json::json!({"__typename":"CheckRun","name":"oversized-url","status":"COMPLETED","conclusion":"FAILURE","detailsUrl":&oversized_url,"checkSuite":{"workflowRun":{"databaseId":779}}}),
    ];
    let output = fixture.run(
        &command,
        &[
            github_ci_response(&fixture.head, &fixture.head, Some("FAILURE"), 4),
            github_completed_suite_response(&fixture.head, Some("FAILURE")),
            github_ci_details_response(
                &fixture.head,
                &fixture.head,
                &mismatched_refs,
                4,
                false,
                None,
            ),
        ],
        false,
    );
    let payload = wait_ci_payload(&output);
    assert_eq!(
        payload["checks"],
        serde_json::json!([
            {"name":"mismatched-run","state":"FAILURE","run_id":"777","url":"https://github.com/123/true/actions/runs/888/job/999"},
            {"name":"invalid-url","state":"FAILURE","run_id":"778"},
            {"name":"invalid-run-id","state":"FAILURE","url":"https://ci.example/check"},
            {"name":"oversized-url","state":"FAILURE","run_id":"779"}
        ])
    );
    assert_eq!(payload["truncated"], true);
    assert!(!String::from_utf8_lossy(&output.stderr).contains("secret"));
    let fixture = GithubWaitCiFixture::new();
    let url_prefix = "https://ci.example/";
    let long_url = format!("{url_prefix}{}", "a".repeat(1024 - url_prefix.len()));
    let long_name = "🧪".repeat(128);
    let oversized_nodes = (0..10)
        .map(|index| {
            serde_json::json!({
                "__typename":"CheckRun",
                "name":&long_name,
                "status":"COMPLETED",
                "conclusion":"FAILURE",
                "detailsUrl":&long_url,
                "checkSuite":{"workflowRun":{"databaseId":index + 1}}
            })
        })
        .collect::<Vec<_>>();
    let output = fixture.run(
        &command,
        &[
            github_ci_response(&fixture.head, &fixture.head, Some("FAILURE"), 10),
            github_completed_suite_response(&fixture.head, Some("FAILURE")),
            github_ci_details_response(
                &fixture.head,
                &fixture.head,
                &oversized_nodes,
                10,
                false,
                None,
            ),
        ],
        false,
    );
    let marker = wait_ci_marker(&output);
    assert!(marker.len() <= 16_384);
    let payload = wait_ci_payload(&output);
    assert_eq!(payload["truncated"], true);
    assert_eq!(payload["checks"].as_array().map(Vec::len), Some(10));
    assert!(payload["checks"].as_array().is_some_and(|checks| {
        checks.iter().all(|check| {
            check["name"]
                .as_str()
                .is_some_and(|name| name.chars().count() == 128)
                && check.get("url").is_none()
        })
    }));

    let fixture = GithubWaitCiFixture::new();
    let nonfailed_nodes = [
        serde_json::json!({"__typename":"CheckRun","name":"success","status":"COMPLETED","conclusion":"SUCCESS"}),
        serde_json::json!({"__typename":"CheckRun","name":"running","status":"IN_PROGRESS","conclusion":null}),
    ];
    let output = fixture.run(
        &command,
        &[
            github_ci_response(&fixture.head, &fixture.head, Some("FAILURE"), 2),
            github_completed_suite_response(&fixture.head, Some("FAILURE")),
            github_ci_details_response(
                &fixture.head,
                &fixture.head,
                &nonfailed_nodes,
                2,
                false,
                None,
            ),
        ],
        false,
    );
    let payload = wait_ci_payload(&output);
    assert_eq!(payload["checks"], serde_json::json!([]));
    assert_eq!(payload["truncated"], true);
    assert_eq!(fixture.gh_calls(), 3);

    let fixture = GithubWaitCiFixture::new();
    let first_page = [
        serde_json::json!({"__typename":"CheckRun","name":"first","status":"COMPLETED","conclusion":"FAILURE"}),
        serde_json::json!({"__typename":"StatusContext","context":"second","state":"FAILURE"}),
    ];
    let second_page = [
        serde_json::json!({"__typename":"CheckRun","name":"third","status":"COMPLETED","conclusion":"TIMED_OUT"}),
        serde_json::json!({"__typename":"StatusContext","context":"fourth","state":"ERROR"}),
    ];
    let output = fixture.run(
        &command,
        &[
            github_ci_response(&fixture.head, &fixture.head, Some("FAILURE"), 4),
            github_completed_suite_response(&fixture.head, Some("FAILURE")),
            github_ci_details_response(
                &fixture.head,
                &fixture.head,
                &first_page,
                4,
                true,
                Some("page-1"),
            ),
            github_ci_details_response(&fixture.head, &fixture.head, &second_page, 4, false, None),
        ],
        false,
    );
    let payload = wait_ci_payload(&output);
    assert_eq!(
        payload["checks"],
        serde_json::json!([
            {"name":"first","state":"FAILURE"},
            {"name":"second","state":"FAILURE"},
            {"name":"third","state":"TIMED_OUT"},
            {"name":"fourth","state":"ERROR"}
        ])
    );
    assert_eq!(payload["truncated"], true);
    assert_eq!(fixture.gh_calls(), 4);

    let fixture = GithubWaitCiFixture::new();
    let output = fixture.run(
        &command,
        &[
            github_ci_response(&fixture.head, &fixture.head, Some("FAILURE"), 1),
            github_completed_suite_response(&fixture.head, Some("FAILURE")),
            github_ci_details_response(
                &fixture.head,
                &fixture.head,
                &[],
                1,
                true,
                Some("empty-page"),
            ),
        ],
        false,
    );
    assert_eq!(wait_ci_payload(&output)["checks"], serde_json::json!([]));
    assert_eq!(wait_ci_payload(&output)["truncated"], true);
    assert_eq!(fixture.gh_calls(), 3);

    let fixture = GithubWaitCiFixture::new();
    let long_name = "x".repeat(130);
    let names = (0..10)
        .map(|index| match index {
            0 => " \tfirst\n".to_owned(),
            1 => long_name.clone(),
            _ => format!("check-{index}"),
        })
        .collect::<Vec<_>>();
    let nodes = names
        .iter()
        .map(|name| serde_json::json!({"__typename":"CheckRun","name":name,"status":"COMPLETED","conclusion":"FAILURE"}))
        .collect::<Vec<_>>();
    let output = fixture.run(
        &command,
        &[
            github_ci_response(&fixture.head, &fixture.head, Some("FAILURE"), 12),
            github_completed_suite_response(&fixture.head, Some("FAILURE")),
            github_ci_details_response(
                &fixture.head,
                &fixture.head,
                &nodes,
                12,
                true,
                Some("page-1"),
            ),
        ],
        false,
    );
    let payload = wait_ci_payload(&output);
    assert_eq!(payload["checks"].as_array().map(Vec::len), Some(10));
    assert_eq!(payload["checks"][0]["name"], "first");
    assert_eq!(
        payload["checks"][1]["name"]
            .as_str()
            .unwrap_or_else(|| panic!("missing cropped check name"))
            .chars()
            .count(),
        128
    );
    assert_eq!(payload["truncated"], true);
    assert_eq!(fixture.gh_calls(), 3);

    let fixture = GithubWaitCiFixture::new();
    let malformed_page = serde_json::json!({
        "data": {
            "repository": {
                "pullRequest": {"headRefOid": &fixture.head},
                "object": {
                    "oid": &fixture.head,
                    "statusCheckRollup": {"contexts": {"totalCount": 1}}
                }
            }
        }
    });
    let output = fixture.run(
        &command,
        &[
            github_ci_response(&fixture.head, &fixture.head, Some("FAILURE"), 1),
            github_completed_suite_response(&fixture.head, Some("FAILURE")),
            malformed_page,
        ],
        false,
    );
    assert_eq!(wait_ci_payload(&output)["checks"], serde_json::json!([]));
    assert_eq!(wait_ci_payload(&output)["truncated"], true);

    let fixture = GithubWaitCiFixture::new();
    let output = fixture.run_detail_error(
        &command,
        &[
            github_ci_response(&fixture.head, &fixture.head, Some("FAILURE"), 1),
            github_completed_suite_response(&fixture.head, Some("FAILURE")),
        ],
    );
    assert_eq!(wait_ci_reason(&output), "ci_failed");
    assert_eq!(wait_ci_payload(&output)["checks"], serde_json::json!([]));
    assert_eq!(wait_ci_payload(&output)["truncated"], true);
    assert_eq!(fixture.gh_calls(), 3);
    assert!(
        !String::from_utf8_lossy(&output.stderr).contains("fake GitHub details response failed")
    );

    let fixture = GithubWaitCiFixture::new();
    let changed_head = "2222222222222222222222222222222222222222";
    let output = fixture.run(
        &command,
        &[
            github_ci_response(changed_head, &fixture.head, Some("SUCCESS"), 1),
            github_ci_response(changed_head, &fixture.head, Some("SUCCESS"), 1),
        ],
        false,
    );
    let terminal = text(&output);
    assert!(!output.status.success(), "{terminal}");
    assert_eq!(wait_ci_reason(&output), "head_mismatch", "{terminal}");
    assert_eq!(wait_ci_payload(&output)["truncated"], false);
    assert_eq!(fixture.gh_calls(), 2);

    let fixture = GithubWaitCiFixture::new();
    let output = fixture.run(
        &command,
        &[serde_json::json!({"errors": [{"message": "query rejected"}]})],
        false,
    );
    let terminal = text(&output);
    assert!(!output.status.success(), "{terminal}");
    assert_eq!(wait_ci_reason(&output), "graphql_error");
    assert_eq!(wait_ci_payload(&output)["truncated"], false);
    assert!(!terminal.contains("query rejected"), "{terminal}");
    assert_eq!(fixture.gh_calls(), 1);
    let fixture = GithubWaitCiFixture::new();
    let output = fixture.run_api_error(&command);
    let terminal = text(&output);
    assert!(!output.status.success(), "{terminal}");
    assert_eq!(wait_ci_reason(&output), "api_error");
    assert_eq!(wait_ci_payload(&output)["truncated"], false);
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("HTTP 502: Bad Gateway (https://api.github.com/graphql)\n")
    );
    // A 5xx is transient: the query is retried until the attempt cap.
    assert_eq!(fixture.gh_calls(), 5);

    let fixture = GithubWaitCiFixture::new();
    let output = fixture.run_network_error(&command);
    let terminal = text(&output);
    assert!(!output.status.success(), "{terminal}");
    assert_eq!(wait_ci_reason(&output), "api_error");
    assert_eq!(wait_ci_payload(&output)["truncated"], false);
    assert_eq!(fixture.gh_calls(), 5);

    let fixture = GithubWaitCiFixture::new();
    let output = fixture.run_with_api_error(&command, &[], false, "auth");
    let terminal = text(&output);
    assert!(!output.status.success(), "{terminal}");
    assert_eq!(wait_ci_reason(&output), "api_error");
    assert_eq!(
        fixture.gh_calls(),
        1,
        "authentication failures are not retried"
    );

    let fixture = GithubWaitCiFixture::new();
    let output = fixture.run_transient_then(
        &command,
        &[
            serde_json::Value::Null,
            serde_json::json!({"errors": [{"message": "query rejected"}]}),
        ],
    );
    let terminal = text(&output);
    assert!(!output.status.success(), "{terminal}");
    assert!(terminal.contains("(attempt 1); retrying"), "{terminal}");
    // The retried query reached GraphQL validation instead of ending as an API error.
    assert_eq!(wait_ci_reason(&output), "graphql_error", "{terminal}");
    assert_eq!(fixture.gh_calls(), 2);

    for (state, check_count) in [(None, 0), (Some("SUCCESS"), 0)] {
        let fixture = GithubWaitCiFixture::new();
        let summary = github_ci_mergeability(
            github_ci_response(&fixture.head, &fixture.head, state, check_count),
            "MERGEABLE",
            "CLEAN",
        );
        let suites = github_ci_suites_response(&fixture.head, &fixture.head, &[], 0, false, None);
        let output = fixture.run(
            &command,
            &[summary.clone(), suites.clone(), summary, suites],
            false,
        );
        let terminal = text(&output);
        assert!(output.status.success(), "{terminal}");
        assert!(
            terminal.contains("confirmed no CI checks or Actions workflows"),
            "{terminal}"
        );
        assert_eq!(fixture.gh_calls(), 4);
        assert_eq!(fixture.date_calls(), 2);
    }

    let fixture = GithubWaitCiFixture::new();
    let pending = github_ci_mergeability(
        github_ci_response(&fixture.head, &fixture.head, Some("PENDING"), 0),
        "MERGEABLE",
        "UNSTABLE",
    );
    let suites = github_ci_suites_response(&fixture.head, &fixture.head, &[], 0, false, None);
    let output = fixture.run(&command, &[pending, suites], true);
    let terminal = text(&output);
    assert!(output.status.success(), "{terminal}");
    assert!(terminal.contains("did not reach readiness"), "{terminal}");
    assert!(!terminal.contains("premise-ci-passed"), "{terminal}");
    assert_eq!(fixture.gh_calls(), 2);

    let fixture = GithubWaitCiFixture::new();
    let failed = github_ci_mergeability(
        github_ci_response(&fixture.head, &fixture.head, Some("FAILURE"), 0),
        "MERGEABLE",
        "UNSTABLE",
    );
    let suites = github_ci_suites_response(&fixture.head, &fixture.head, &[], 0, false, None);
    let details = github_ci_details_response(&fixture.head, &fixture.head, &[], 0, false, None);
    let output = fixture.run(&command, &[failed, suites, details], false);
    assert!(!output.status.success(), "{}", text(&output));
    assert_eq!(wait_ci_reason(&output), "ci_failed");
    assert_eq!(fixture.gh_calls(), 3);

    let fixture = GithubWaitCiFixture::new();
    let absent = github_ci_mergeability(
        github_ci_response(&fixture.head, &fixture.head, None, 0),
        "MERGEABLE",
        "CLEAN",
    );
    let api_error = serde_json::json!({
        "errors": [{"message": "Resource not accessible by integration"}]
    });
    let output = fixture.run(&command, &[absent, api_error], false);
    let terminal = text(&output);
    assert!(!output.status.success(), "{terminal}");
    assert_eq!(wait_ci_reason(&output), "api_error", "{terminal}");
    assert!(!terminal.contains("premise-ci-passed"), "{terminal}");
    assert_eq!(fixture.gh_calls(), 2);

    let fixture = GithubWaitCiFixture::new();
    let output = fixture.run(
        &command,
        &[github_ci_response(
            &fixture.head,
            &fixture.head,
            Some("PENDING"),
            1,
        )],
        true,
    );
    let terminal = text(&output);
    assert!(output.status.success(), "{terminal}");
    assert!(
        terminal.contains("no code failure was reported"),
        "{terminal}"
    );
    assert_eq!(fixture.gh_calls(), 1);

    let fixture = GithubWaitCiFixture::new();
    let output = fixture.run(
        &command,
        &[
            github_ci_response(&fixture.head, &fixture.head, Some("SUCCESS"), 1),
            github_ci_suites_response(
                &fixture.head,
                &fixture.head,
                &[github_workflow_run_suite("IN_PROGRESS", None)],
                1,
                false,
                None,
            ),
        ],
        true,
    );
    let terminal = text(&output);
    assert!(output.status.success(), "{terminal}");
    assert!(
        terminal.contains("no code failure was reported"),
        "{terminal}"
    );
    assert_eq!(fixture.gh_calls(), 2);
    assert_eq!(fixture.date_calls(), 2);
}
#[cfg(unix)]
#[test]
fn builtin_github_wait_ci_tracks_workflow_run_completion_timeline() {
    let fixture = GithubWaitCiFixture::new();
    let command = builtin_wait_ci_command("tdd");
    let output = fixture.run(
        &command,
        &[
            github_ci_response(&fixture.head, &fixture.head, Some("SUCCESS"), 1),
            github_ci_details_response(
                &fixture.head,
                &fixture.head,
                &[github_workflow_run_check("QUEUED", None)],
                1,
                false,
                None,
            ),
            github_ci_response(&fixture.head, &fixture.head, Some("SUCCESS"), 1),
            github_ci_details_response(
                &fixture.head,
                &fixture.head,
                &[github_workflow_run_check("IN_PROGRESS", None)],
                1,
                false,
                None,
            ),
            github_ci_response(&fixture.head, &fixture.head, Some("SUCCESS"), 1),
            github_ci_details_response(
                &fixture.head,
                &fixture.head,
                &[github_workflow_run_check("COMPLETED", Some("SUCCESS"))],
                1,
                false,
                None,
            ),
            github_ci_response(&fixture.head, &fixture.head, Some("SUCCESS"), 1),
            github_ci_details_response(
                &fixture.head,
                &fixture.head,
                &[github_workflow_run_check("COMPLETED", Some("SUCCESS"))],
                1,
                false,
                None,
            ),
        ],
        false,
    );
    assert!(output.status.success(), "{}", text(&output));
    assert_eq!(fixture.gh_calls(), 8);
}
#[cfg(unix)]
#[test]
fn builtin_github_wait_ci_checks_workflow_runs_across_detail_pages() {
    let fixture = GithubWaitCiFixture::new();
    let command = builtin_wait_ci_command("tdd");
    let completed = github_workflow_run_suite("COMPLETED", Some("SUCCESS"));
    let queued = github_workflow_run_suite("QUEUED", None);
    let first_page = || {
        github_ci_suites_response(
            &fixture.head,
            &fixture.head,
            std::slice::from_ref(&completed),
            2,
            true,
            Some("page-1"),
        )
    };
    let second_page = |suite: &serde_json::Value| {
        github_ci_suites_response(
            &fixture.head,
            &fixture.head,
            std::slice::from_ref(suite),
            2,
            false,
            None,
        )
    };
    let output = fixture.run(
        &command,
        &[
            github_ci_response(&fixture.head, &fixture.head, Some("SUCCESS"), 2),
            first_page(),
            second_page(&queued),
            github_ci_response(&fixture.head, &fixture.head, Some("SUCCESS"), 2),
            first_page(),
            second_page(&completed),
            github_ci_response(&fixture.head, &fixture.head, Some("SUCCESS"), 2),
            first_page(),
            second_page(&completed),
        ],
        false,
    );
    assert!(output.status.success(), "{}", text(&output));
    assert_eq!(fixture.gh_calls(), 9);
}
#[cfg(unix)]
#[test]
fn builtin_github_wait_ci_waits_for_queued_suite_without_checkrun_context() {
    let fixture = GithubWaitCiFixture::new();
    let command = builtin_wait_ci_command("tdd");
    let queued = github_workflow_run_suite("QUEUED", None);
    let completed = github_workflow_run_suite("COMPLETED", Some("SUCCESS"));
    let output = fixture.run(
        &command,
        &[
            github_ci_response(&fixture.head, &fixture.head, Some("SUCCESS"), 1),
            github_ci_suites_response(
                &fixture.head,
                &fixture.head,
                std::slice::from_ref(&queued),
                1,
                false,
                None,
            ),
            github_ci_response(&fixture.head, &fixture.head, Some("SUCCESS"), 1),
            github_ci_suites_response(
                &fixture.head,
                &fixture.head,
                std::slice::from_ref(&completed),
                1,
                false,
                None,
            ),
            github_ci_response(&fixture.head, &fixture.head, Some("SUCCESS"), 1),
            github_ci_suites_response(
                &fixture.head,
                &fixture.head,
                std::slice::from_ref(&completed),
                1,
                false,
                None,
            ),
        ],
        false,
    );
    assert!(output.status.success(), "{}", text(&output));
    assert_eq!(fixture.gh_calls(), 6);
}

#[cfg(unix)]
#[test]
fn builtin_github_wait_ci_requires_two_consecutive_ready_polls() {
    let fixture = GithubWaitCiFixture::new();
    let command = builtin_wait_ci_command("tdd");
    let run_ready = github_workflow_run_check("COMPLETED", Some("SUCCESS"));
    let output = fixture.run(
        &command,
        &[
            github_ci_response(&fixture.head, &fixture.head, Some("SUCCESS"), 1),
            github_ci_details_response(
                &fixture.head,
                &fixture.head,
                std::slice::from_ref(&run_ready),
                1,
                false,
                None,
            ),
            github_ci_response(&fixture.head, &fixture.head, Some("PENDING"), 1),
            github_ci_response(&fixture.head, &fixture.head, Some("SUCCESS"), 1),
            github_ci_details_response(
                &fixture.head,
                &fixture.head,
                std::slice::from_ref(&run_ready),
                1,
                false,
                None,
            ),
            github_ci_response(&fixture.head, &fixture.head, Some("SUCCESS"), 1),
            github_ci_details_response(
                &fixture.head,
                &fixture.head,
                std::slice::from_ref(&run_ready),
                1,
                false,
                None,
            ),
        ],
        false,
    );
    assert!(output.status.success(), "{}", text(&output));
    assert_eq!(fixture.gh_calls(), 7);
}

#[cfg(unix)]
#[test]
fn builtin_github_wait_ci_ignores_queued_third_party_checks_without_workflow_run() {
    let fixture = GithubWaitCiFixture::new();
    let command = builtin_wait_ci_command("tdd");
    let third_party = serde_json::json!({
        "__typename":"CheckRun",
        "name":"third-party-app",
        "status":"QUEUED",
        "conclusion":null,
        "checkSuite":{"workflowRun":null}
    });
    let response =
        github_ci_details_response(&fixture.head, &fixture.head, &[third_party], 1, false, None);
    let output = fixture.run(
        &command,
        &[
            github_ci_response(&fixture.head, &fixture.head, Some("SUCCESS"), 1),
            response.clone(),
            github_ci_response(&fixture.head, &fixture.head, Some("SUCCESS"), 1),
            response,
        ],
        false,
    );
    assert!(output.status.success(), "{}", text(&output));
    assert_eq!(fixture.gh_calls(), 4);
}

#[cfg(unix)]
#[test]
fn builtin_github_wait_ci_fails_for_completed_failed_workflow_run() {
    let fixture = GithubWaitCiFixture::new();
    let command = builtin_wait_ci_command("tdd");
    let failed_run = github_workflow_run_check("COMPLETED", Some("FAILURE"));
    let output = fixture.run(
        &command,
        &[
            github_ci_response(&fixture.head, &fixture.head, Some("SUCCESS"), 1),
            github_ci_details_response(
                &fixture.head,
                &fixture.head,
                std::slice::from_ref(&failed_run),
                1,
                false,
                None,
            ),
            github_ci_details_response(
                &fixture.head,
                &fixture.head,
                std::slice::from_ref(&failed_run),
                1,
                false,
                None,
            ),
        ],
        false,
    );
    assert!(!output.status.success(), "{}", text(&output));
    assert_eq!(wait_ci_reason(&output), "ci_failed");
    assert_eq!(
        wait_ci_payload(&output)["checks"],
        serde_json::json!([{
            "name":"build",
            "state":"FAILURE",
            "run_id":"901",
            "job_id":"902",
            "url":"https://github.com/123/true/actions/runs/901/job/902"
        }])
    );
    assert_eq!(fixture.gh_calls(), 3);
}
#[cfg(unix)]
#[test]
fn builtin_github_wait_ci_collects_failures_after_all_suites_finish() {
    let fixture = GithubWaitCiFixture::new();
    let command = builtin_wait_ci_command("tdd");
    let failed_suite = github_workflow_run_suite("COMPLETED", Some("FAILURE"));
    let running_suite = github_workflow_run_suite("IN_PROGRESS", None);
    let successful_suite = github_workflow_run_suite("COMPLETED", Some("SUCCESS"));
    let failed_check = serde_json::json!({
        "__typename":"CheckRun",
        "name":"unit-tests",
        "status":"COMPLETED",
        "conclusion":"FAILURE",
        "detailsUrl":"https://github.com/123/true/actions/runs/901/job/902",
        "checkSuite":{
            "status":"COMPLETED",
            "conclusion":"FAILURE",
            "workflowRun":{"databaseId":901}
        }
    });
    let output = fixture.run(
        &command,
        &[
            github_ci_response(&fixture.head, &fixture.head, Some("FAILURE"), 1),
            github_ci_suites_response(
                &fixture.head,
                &fixture.head,
                &[failed_suite.clone(), running_suite],
                2,
                false,
                None,
            ),
            github_ci_response(&fixture.head, &fixture.head, Some("FAILURE"), 1),
            github_ci_suites_response(
                &fixture.head,
                &fixture.head,
                &[failed_suite, successful_suite],
                2,
                false,
                None,
            ),
            github_ci_details_response(
                &fixture.head,
                &fixture.head,
                &[failed_check],
                1,
                false,
                None,
            ),
        ],
        false,
    );
    let terminal = text(&output);
    assert!(!output.status.success(), "{terminal}");
    assert_eq!(wait_ci_reason(&output), "ci_failed");
    assert_eq!(
        wait_ci_payload(&output)["checks"],
        serde_json::json!([{
            "name":"unit-tests",
            "state":"FAILURE",
            "run_id":"901",
            "job_id":"902",
            "url":"https://github.com/123/true/actions/runs/901/job/902"
        }])
    );
    assert_eq!(fixture.gh_calls(), 5);
}
#[cfg(unix)]
#[test]
fn builtin_github_wait_ci_reports_known_failure_when_other_suite_times_out() {
    let fixture = GithubWaitCiFixture::new();
    let command = builtin_wait_ci_command("tdd");
    let failed_suite = github_workflow_run_suite("COMPLETED", Some("FAILURE"));
    let running_suite = github_workflow_run_suite("IN_PROGRESS", None);
    let failed_check = serde_json::json!({
        "__typename":"CheckRun",
        "name":"lint",
        "status":"COMPLETED",
        "conclusion":"FAILURE",
        "detailsUrl":"https://github.com/123/true/actions/runs/901/job/902",
        "checkSuite":{
            "status":"COMPLETED",
            "conclusion":"FAILURE",
            "workflowRun":{"databaseId":901}
        }
    });
    let output = fixture.run(
        &command,
        &[
            github_ci_response(&fixture.head, &fixture.head, Some("FAILURE"), 1),
            github_ci_suites_response(
                &fixture.head,
                &fixture.head,
                &[failed_suite, running_suite],
                2,
                false,
                None,
            ),
            github_ci_details_response(
                &fixture.head,
                &fixture.head,
                &[failed_check],
                1,
                false,
                None,
            ),
        ],
        true,
    );
    let terminal = text(&output);
    assert!(!output.status.success(), "{terminal}");
    assert_eq!(wait_ci_reason(&output), "ci_failed");
    assert_eq!(wait_ci_payload(&output)["checks"][0]["name"], "lint");
    assert_eq!(fixture.gh_calls(), 3);
}
#[cfg(unix)]
#[test]
fn builtin_github_wait_ci_fails_for_completed_suite_without_checkrun_context() {
    let fixture = GithubWaitCiFixture::new();
    let command = builtin_wait_ci_command("tdd");
    let failed_suite = github_workflow_run_suite("COMPLETED", Some("FAILURE"));
    let status_context = serde_json::json!({
        "__typename":"StatusContext",
        "context":"external-gate",
        "state":"SUCCESS"
    });
    let output = fixture.run(
        &command,
        &[
            github_ci_response(&fixture.head, &fixture.head, Some("SUCCESS"), 1),
            github_ci_suites_response(
                &fixture.head,
                &fixture.head,
                std::slice::from_ref(&failed_suite),
                1,
                false,
                None,
            ),
            github_ci_details_response(
                &fixture.head,
                &fixture.head,
                &[status_context],
                1,
                false,
                None,
            ),
        ],
        false,
    );
    assert!(!output.status.success(), "{}", text(&output));
    assert_eq!(wait_ci_reason(&output), "ci_failed");
    assert_eq!(wait_ci_payload(&output)["checks"], serde_json::json!([]));
    assert_eq!(fixture.gh_calls(), 3);
}

#[cfg(unix)]
#[test]
fn builtin_github_wait_ci_allows_transient_head_mismatch_but_rejects_persistent_mismatch() {
    let command = builtin_wait_ci_command("tdd");
    let changed_head = "2222222222222222222222222222222222222222";
    let fixture = GithubWaitCiFixture::new();
    let run_ready = github_workflow_run_check("COMPLETED", Some("SUCCESS"));
    let output = fixture.run(
        &command,
        &[
            github_ci_response(changed_head, &fixture.head, Some("SUCCESS"), 1),
            github_ci_response(&fixture.head, &fixture.head, Some("SUCCESS"), 1),
            github_ci_details_response(
                &fixture.head,
                &fixture.head,
                std::slice::from_ref(&run_ready),
                1,
                false,
                None,
            ),
            github_ci_response(&fixture.head, &fixture.head, Some("SUCCESS"), 1),
            github_ci_details_response(
                &fixture.head,
                &fixture.head,
                std::slice::from_ref(&run_ready),
                1,
                false,
                None,
            ),
        ],
        false,
    );
    assert!(output.status.success(), "{}", text(&output));
    assert_eq!(fixture.gh_calls(), 5);

    let fixture = GithubWaitCiFixture::new();
    let output = fixture.run(
        &command,
        &[
            github_ci_response(changed_head, &fixture.head, Some("SUCCESS"), 1),
            github_ci_response(changed_head, &fixture.head, Some("SUCCESS"), 1),
        ],
        false,
    );
    assert!(!output.status.success(), "{}", text(&output));
    assert_eq!(
        wait_ci_reason(&output),
        "head_mismatch",
        "{}",
        text(&output)
    );
    assert_eq!(fixture.gh_calls(), 2);
}

#[cfg(unix)]
#[test]
fn builtin_github_wait_ci_retains_failures_with_malformed_optional_run_refs() {
    let fixture = GithubWaitCiFixture::new();
    let command = builtin_wait_ci_command("tdd");
    let nodes = [
        serde_json::json!({
            "__typename":"CheckRun",
            "name":"valid",
            "status":"COMPLETED",
            "conclusion":"FAILURE",
            "detailsUrl":"https://ci.example/valid",
            "checkSuite":{"workflowRun":{"databaseId":123}}
        }),
        serde_json::json!({
            "__typename":"CheckRun",
            "name":"invalid-suite",
            "status":"COMPLETED",
            "conclusion":"FAILURE",
            "detailsUrl":"https://ci.example/invalid-suite",
            "checkSuite":"invalid"
        }),
        serde_json::json!({
            "__typename":"CheckRun",
            "name":"invalid-workflow",
            "status":"COMPLETED",
            "conclusion":"FAILURE",
            "detailsUrl":"https://ci.example/invalid-workflow",
            "checkSuite":{"workflowRun":[]}
        }),
        serde_json::json!({
            "__typename":"CheckRun",
            "name":"non-actions",
            "status":"COMPLETED",
            "conclusion":"FAILURE",
            "detailsUrl":"https://ci.example/non-actions",
            "checkSuite":{"workflowRun":null}
        }),
    ];
    let output = fixture.run(
        &command,
        &[
            github_ci_response(&fixture.head, &fixture.head, Some("FAILURE"), nodes.len()),
            github_completed_suite_response(&fixture.head, Some("FAILURE")),
            github_ci_details_response(
                &fixture.head,
                &fixture.head,
                &nodes,
                nodes.len(),
                false,
                None,
            ),
        ],
        false,
    );
    assert!(!output.status.success(), "{}", text(&output));
    assert_eq!(wait_ci_reason(&output), "ci_failed");
    assert_eq!(
        wait_ci_payload(&output)["checks"],
        serde_json::json!([
            {"name":"valid","state":"FAILURE","run_id":"123","url":"https://ci.example/valid"},
            {"name":"invalid-suite","state":"FAILURE","url":"https://ci.example/invalid-suite"},
            {"name":"invalid-workflow","state":"FAILURE","url":"https://ci.example/invalid-workflow"},
            {"name":"non-actions","state":"FAILURE","url":"https://ci.example/non-actions"}
        ])
    );
    assert_eq!(wait_ci_payload(&output)["truncated"], true);
}

#[cfg(unix)]
#[test]
fn builtin_gitlab_wait_ci_markers_classify_failure_and_untrusted_responses() {
    let command =
        builtin_wait_ci_command_for_url("tdd", "https://gitlab.com/owner/repo/-/merge_requests/42");

    let output = run_gitlab_wait_ci_command_with_details(
        &command,
        r#"{"id":1,"status":"failed"}"#,
        r#"{"id":1,"status":"failed","jobs":[{"id":21,"name":"unit tests","status":"failed","web_url":"https://user:password@gitlab.com/owner/repo/-/jobs/21?private_token=secret#private"},{"id":22,"name":"passing job","status":"success"}]}"#,
        0,
        "",
    );
    assert!(!output.status.success(), "{}", text(&output));
    let payload = wait_ci_payload(&output);
    assert_eq!(
        payload["checks"],
        serde_json::json!([{
            "name":"unit tests",
            "state":"failed",
            "run_id":"1",
            "job_id":"21",
            "url":"https://gitlab.com/owner/repo/-/jobs/21"
        }])
    );
    assert_eq!(payload["truncated"], true);
    assert_eq!(wait_ci_reason(&output), "ci_failed");
    assert!(!String::from_utf8_lossy(&output.stderr).contains("password"));
    assert!(!String::from_utf8_lossy(&output.stderr).contains("secret"));
    let invalid_refs = serde_json::json!({
        "id": 1,
        "status": "failed",
        "jobs": [{"id":"21", "name":"still failed", "status":"failed", "web_url":"javascript:do-not-export"}]
    })
    .to_string();
    let output = run_gitlab_wait_ci_command(&command, &invalid_refs, 0, "");
    let payload = wait_ci_payload(&output);
    assert_eq!(
        payload["checks"],
        serde_json::json!([{"name":"still failed","state":"failed","run_id":"1"}])
    );
    assert_eq!(payload["truncated"], true);

    let long_name = format!("  {} \u{1}", "job".repeat(50));
    let response = serde_json::json!({
        "id": 1,
        "status": "failed",
        "jobs": [{"id": 21, "name": long_name, "status": "failed"}]
    })
    .to_string();
    let output = run_gitlab_wait_ci_command(&command, &response, 0, "");
    let payload = wait_ci_payload(&output);
    assert_eq!(
        payload["checks"][0]["name"]
            .as_str()
            .unwrap_or_else(|| panic!("missing cropped GitLab job name"))
            .chars()
            .count(),
        128
    );
    assert_eq!(payload["truncated"], true);

    let output = run_gitlab_wait_ci_command(
        &command,
        r#"{"id":1,"status":"failed","jobs":"malformed"}"#,
        0,
        "",
    );
    assert_eq!(wait_ci_payload(&output)["checks"], serde_json::json!([]));
    assert_eq!(wait_ci_payload(&output)["truncated"], true);

    let output = run_gitlab_wait_ci_command(&command, "", 1, "");
    assert!(!output.status.success(), "{}", text(&output));
    assert_eq!(wait_ci_reason(&output), "api_error");
    assert_eq!(wait_ci_payload(&output)["truncated"], false);

    let output = run_gitlab_wait_ci_command(
        &command,
        "",
        1,
        "GET https://gitlab.example/api/v4/projects/1/pipelines/latest: 404 {message: 404 Not Found}",
    );
    assert!(!output.status.success(), "{}", text(&output));
    assert_eq!(wait_ci_reason(&output), "api_error");
    assert_eq!(wait_ci_payload(&output)["truncated"], false);

    let output = run_gitlab_wait_ci_command(&command, "not-json", 0, "");
    assert!(!output.status.success(), "{}", text(&output));
    assert_eq!(wait_ci_reason(&output), "invalid_ci_state");
    assert_eq!(wait_ci_payload(&output)["truncated"], false);

    let output = run_gitlab_wait_ci_command(&command, r#"{"status":"secret raw status"}"#, 0, "");
    assert!(!output.status.success(), "{}", text(&output));
    assert_eq!(wait_ci_reason(&output), "unknown_state");
    assert_eq!(wait_ci_payload(&output)["truncated"], false);
    assert!(!String::from_utf8_lossy(&output.stderr).contains("secret raw status"));
}
#[cfg(unix)]
#[test]
fn builtin_gitlab_wait_ci_rejects_unmatched_pipeline_details() {
    let command =
        builtin_wait_ci_command_for_url("tdd", "https://gitlab.com/owner/repo/-/merge_requests/42");
    for (status_response, details_response) in [
        (
            r#"{"id":1,"status":"failed"}"#,
            r#"{"id":2,"status":"failed","jobs":[{"id":21,"name":"other pipeline job","status":"failed"}]}"#,
        ),
        (
            r#"{"id":1,"status":"failed"}"#,
            r#"{"status":"failed","jobs":[{"id":21,"name":"unknown pipeline job","status":"failed"}]}"#,
        ),
        (
            r#"{"status":"failed"}"#,
            r#"{"id":1,"status":"failed","jobs":[{"id":21,"name":"unobserved pipeline job","status":"failed"}]}"#,
        ),
    ] {
        let output = run_gitlab_wait_ci_command_with_details(
            &command,
            status_response,
            details_response,
            0,
            "",
        );
        assert_eq!(wait_ci_reason(&output), "ci_failed");
        let payload = wait_ci_payload(&output);
        assert_eq!(payload["checks"], serde_json::json!([]));
        assert_eq!(payload["truncated"], true);
    }
}
#[cfg(unix)]
#[test]
fn builtin_gitlab_wait_ci_pending_timeout_is_not_a_code_failure() {
    let command =
        builtin_wait_ci_command_for_url("tdd", "https://gitlab.com/owner/repo/-/merge_requests/42");
    let output = run_gitlab_wait_ci_command(&command, r#"{"id":1,"status":"running"}"#, 0, "");
    let terminal = text(&output);
    assert!(output.status.success(), "{terminal}");
    assert!(
        terminal.contains(
            "GitLab CI remained pending at the wait deadline; no code failure was reported."
        ),
        "{terminal}"
    );
}
