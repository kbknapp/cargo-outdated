use std::{
    fs::{self, OpenOptions},
    io::Write,
};

use cargo_test_support::{
    Project, cargo_test, paths,
    prelude::IntoData,
    project,
    registry::{Package, registry_path},
    str,
};
use jiff::{SignedDuration, Timestamp, Unit};

#[cargo_test]
fn available_update() {
    let project = locked_project();
    Package::new("example-dep", "1.0.1").local(true).publish();

    assert_output(
        &project,
        str![[r#"
Name         Project  Compat  Latest  Kind    Platform
----         -------  ------  ------  ----    --------
example-dep  1.0.0    1.0.1   1.0.1   Normal  ---

"#]],
    );
}

#[cargo_test]
fn no_update_required() {
    let project = locked_project();

    assert_output(
        &project,
        str![[r#"
All dependencies are up to date, yay!

"#]],
    );
}

#[cargo_test]
fn workspace_dependency_update() {
    local_registry();
    Package::new("example-dep", "1.0.0").local(true).publish();

    let mut builder = project().file(
        "Cargo.toml",
        r#"
[workspace]
resolver = "2"
members = ["one", "two"]

[workspace.dependencies]
example-dep = "1.0"
"#,
    );
    for name in ["one", "two"] {
        builder = builder
            .file(
                format!("{name}/Cargo.toml"),
                &format!(
                    r#"
[package]
name = "{name}"
version = "0.1.0"
edition = "2021"

[dependencies]
example-dep.workspace = true
"#,
                ),
            )
            .file(format!("{name}/src/lib.rs"), "");
    }
    let project = builder.build();
    generate_lockfile(&project);
    Package::new("example-dep", "1.0.1").local(true).publish();

    assert_output(
        &project,
        str![[r#"
Workspace
================
Name         Project  Compat  Latest  Kind    Platform
----         -------  ------  ------  ----    --------
example-dep  1.0.0    ---     1.0.1   Normal  ---

"#]],
    );
}

#[cargo_test]
fn inherited_dependency_update() {
    local_registry();
    Package::new("runtime", "1.0.0").local(true).publish();
    Package::new("generator", "1.0.0")
        .dep("runtime", "^1.0.0")
        .local(true)
        .publish();

    let project = project()
        .file(
            "Cargo.toml",
            r#"
[workspace]
members = ["member"]
resolver = "2"

[workspace.dependencies]
runtime = "=1.0.0"
"#,
        )
        .file(
            "member/Cargo.toml",
            r#"
[package]
name = "member"
version = "0.1.0"
edition = "2021"

[dependencies]
runtime = { workspace = true }
generator = "=1.0.0"
"#,
        )
        .file("member/src/lib.rs", "")
        .build();
    generate_lockfile(&project);

    Package::new("runtime", "1.0.1").local(true).publish();
    Package::new("generator", "1.0.1")
        .dep("runtime", "^1.0.1")
        .local(true)
        .publish();

    assert_output(
        &project,
        str![[r#"
Workspace
================
Name     Project  Compat  Latest  Kind    Platform
----     -------  ------  ------  ----    --------
runtime  1.0.0    ---     1.0.1   Normal  ---

member
================
Name       Project  Compat  Latest  Kind    Platform
----       -------  ------  ------  ----    --------
generator  1.0.0    ---     1.0.1   Normal  ---

"#]],
    );
}

#[cargo_test]
fn relative_patch_in_virtual_workspace() {
    local_registry();
    Package::new("example-dep", "1.0.0").local(true).publish();

    project()
        .at("patched")
        .file(
            "Cargo.toml",
            r#"
[package]
name = "patched-dep"
version = "1.0.0"
edition = "2021"
"#,
        )
        .file("src/lib.rs", "")
        .build();

    let project = project()
        .at("workspace")
        .file(
            "Cargo.toml",
            r#"
[workspace]
resolver = "2"
members = ["member"]

[patch.crates-io]
patched-dep = { path = "../patched" }
"#,
        )
        .file(
            "member/Cargo.toml",
            r#"
[package]
name = "member"
version = "0.1.0"
edition = "2021"

[dependencies]
example-dep = "=1.0.0"
patched-dep = "1.0"
"#,
        )
        .file("member/src/lib.rs", "")
        .build();
    generate_lockfile(&project);
    Package::new("example-dep", "1.0.1").local(true).publish();

    assert_output(
        &project,
        str![[r#"
member
================
Name         Project  Compat  Latest  Kind    Platform
----         -------  ------  ------  ----    --------
example-dep  1.0.0    ---     1.0.1   Normal  ---

"#]],
    );
}

#[cargo_test]
fn absolute_workspace_paths() {
    local_registry();
    Package::new("example-dep", "1.0.0").local(true).publish();

    let root = paths::root().join("build");
    let root_path = toml::Value::String(root.to_str().unwrap().to_owned());
    let member_path = toml::Value::String(root.join("src/core").to_str().unwrap().to_owned());
    let project = project()
        .at(&root)
        .file(
            "Cargo.toml",
            &format!(
                r#"
[package]
name = "example"
version = "0.1.0"
edition = "2021"

[workspace]
resolver = "2"
members = [{member_path}]
default-members = [{member_path}]

[workspace.dependencies]
example-core = {{ path = {member_path} }}

[dependencies]
example-core.workspace = true
example-dep = "1.0"
"#,
            ),
        )
        .file("src/lib.rs", "")
        .file(
            "src/core/Cargo.toml",
            &format!(
                r#"
[package]
name = "example-core"
workspace = {root_path}
version = "0.1.0"
edition = "2021"
"#,
            ),
        )
        .file("src/core/src/lib.rs", "")
        .build();
    generate_lockfile(&project);
    Package::new("example-dep", "1.0.1").local(true).publish();
}

#[cfg(unix)]
#[cargo_test]
fn read_only_manifest_and_lockfile() {
    use std::os::unix::fs::PermissionsExt;

    let project = locked_project();
    Package::new("example-dep", "1.0.1").local(true).publish();
    for file in ["Cargo.toml", "Cargo.lock"] {
        fs::set_permissions(project.root().join(file), fs::Permissions::from_mode(0o444)).unwrap();
    }

    assert_output(
        &project,
        str![[r#"
Name         Project  Compat  Latest  Kind    Platform
----         -------  ------  ------  ----    --------
example-dep  1.0.0    1.0.1   1.0.1   Normal  ---

"#]],
    );
}

fn locked_project() -> Project {
    local_registry();
    let pubtime = Timestamp::now().round((Unit::Second, 1)).unwrap()
        - SignedDuration::from_hours(52 * 7 * 24);
    Package::new("example-dep", "1.0.0")
        .local(true)
        .pubtime(&pubtime.to_string())
        .publish();

    let project = project()
        .file(
            "Cargo.toml",
            r#"
[package]
name = "example"
version = "0.1.0"
edition = "2021"

[dependencies]
example-dep = "1.0"
"#,
        )
        .file("src/lib.rs", "")
        .build();

    generate_lockfile(&project);
    project
}

fn generate_lockfile(project: &Project) {
    project
        .process(env!("CARGO"))
        .args(&["generate-lockfile", "--offline"])
        .run();
}

fn assert_output(project: &Project, stdout: impl IntoData) {
    let output = project
        .process(env!("CARGO_BIN_EXE_cargo-outdated"))
        .args(&["outdated", "--offline", "--depth", "1", "--color", "never"])
        .with_stdout_data(stdout)
        .run();

    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(
        stderr
            .lines()
            .all(|line| cfg!(feature = "debug") && line.trim_start().starts_with("DEBUG ")),
        "unexpected stderr:\n{stderr}"
    );
}

fn local_registry() {
    fs::create_dir_all(paths::cargo_home()).unwrap();
    let registry = toml::Value::String(registry_path().to_str().unwrap().to_owned());
    fs::write(
        paths::cargo_home().join("config.toml"),
        format!(
            r#"
[source.crates-io]
replace-with = "test-registry"

[source.test-registry]
local-registry = {registry}
"#
        ),
    )
    .unwrap();
}

#[cargo_test]
fn too_recent_available_update() {
    let project = locked_project();

    {
        let mut file = OpenOptions::new()
            .append(true)
            .open(paths::cargo_home().join("config.toml"))
            .unwrap();
        write!(
            file,
            r#"
[registry]
global-min-publish-age = "7 days"
"#,
        )
        .unwrap();
    }
    Package::new("example-dep", "1.0.1")
        .local(true)
        .pubtime(&(Timestamp::now().round((Unit::Second, 1)).unwrap()).to_string())
        .publish();
    assert_output(
        &project,
        str![[r#"
All dependencies are up to date, yay!

"#]],
    );
}

#[cargo_test]
fn too_recent_available_update_per_registry_setting() {
    let project = locked_project();

    {
        let mut file = OpenOptions::new()
            .append(true)
            .open(paths::cargo_home().join("config.toml"))
            .unwrap();
        write!(
            file,
            r#"
[registries.crates-io]
min-publish-age = "7 days"
"#,
        )
        .unwrap();
    }
    Package::new("example-dep", "1.0.1")
        .local(true)
        .pubtime(&(Timestamp::now().round((Unit::Second, 1)).unwrap()).to_string())
        .publish();
    assert_output(
        &project,
        str![[r#"
All dependencies are up to date, yay!

"#]],
    );
}

#[cargo_test]
fn available_update_without_pubtime() {
    let project = locked_project();

    {
        let mut file = OpenOptions::new()
            .append(true)
            .open(paths::cargo_home().join("config.toml"))
            .unwrap();
        write!(
            file,
            r#"
[registry]
global-min-publish-age = "7 days"
"#,
        )
        .unwrap();
    }
    Package::new("example-dep", "1.0.1").local(true).publish();
    assert_output(
        &project,
        str![[r#"
Name         Project  Compat  Latest  Kind    Platform
----         -------  ------  ------  ----    --------
example-dep  1.0.0    1.0.1   1.0.1   Normal  ---

"#]],
    );
}

#[cargo_test]
fn old_enough_available_update() {
    let project = locked_project();

    {
        let mut file = OpenOptions::new()
            .append(true)
            .open(paths::cargo_home().join("config.toml"))
            .unwrap();
        write!(
            file,
            r#"
[registry]
global-min-publish-age = "7 days"
"#,
        )
        .unwrap();
    }
    // Old enough to keep
    let now = Timestamp::now().round((Unit::Second, 1)).unwrap();
    let pubtime = now - SignedDuration::from_hours(8 * 24);
    Package::new("example-dep", "1.0.1")
        .local(true)
        .pubtime(&pubtime.to_string())
        .publish();
    // Too recent to keep
    Package::new("example-dep", "1.0.2")
        .local(true)
        .pubtime(&now.to_string())
        .publish();

    assert_output(
        &project,
        str![[r#"
Name         Project  Compat  Latest  Kind    Platform
----         -------  ------  ------  ----    --------
example-dep  1.0.0    1.0.1   1.0.1   Normal  ---

"#]],
    );
}
