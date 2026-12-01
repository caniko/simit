use std::{fs, os::unix::fs::PermissionsExt, process::Command};

use tempfile::TempDir;

use super::NIX_FORMAT_COMMAND;

fn executable(path: &std::path::Path, contents: &str) {
    fs::write(path, contents).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn declared_formatter_failures_never_fall_back_to_cargo_or_ambient_treefmt() {
    let temp = TempDir::new().unwrap();
    let root = temp.path();
    let bin = root.join("bin");
    let wrapper = root.join("wrapper");
    fs::create_dir(&bin).unwrap();
    let shell = std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|path| path.join("sh"))
        .find(|path| path.is_file())
        .unwrap();
    std::os::unix::fs::symlink(&shell, bin.join("sh")).unwrap();
    fs::create_dir_all(wrapper.join("bin")).unwrap();
    fs::create_dir(root.join("nix")).unwrap();
    fs::write(root.join("nix/treefmt.nix"), "{}").unwrap();
    executable(
        &bin.join("nix"),
        "#!/bin/sh\ncase $1 in eval) test \"$MODE\" != eval-failed || exit 7; if [ \"$MODE\" != missing ]; then case \"$*\" in *f.drvPath*) echo /fixture.drv;; *) echo treefmt;; esac; fi;; build) echo \"$WRAPPER\";; develop) echo nix-develop; shift 2; exec \"$@\";; *) exit 98;; esac\n",
    );
    executable(&bin.join("cargo"), "#!/bin/sh\necho cargo-fallback\n");
    executable(&bin.join("treefmt"), "#!/bin/sh\necho ambient-treefmt\n");
    let run = |mode: &str| {
        Command::new(&shell)
            .current_dir(root)
            .env("PATH", &bin)
            .env("MODE", mode)
            .env("WRAPPER", &wrapper)
            .args(["-c", NIX_FORMAT_COMMAND])
            .output()
            .unwrap()
    };
    for (mode, expected) in [("eval-failed", 7), ("no-executable", 1)] {
        let output = run(mode);
        assert_eq!(output.status.code(), Some(expected));
        assert_eq!(output.stdout.as_slice(), b"");
    }
    executable(
        &wrapper.join("bin/treefmt"),
        "#!/bin/sh\ntest \"$1\" = --ci || exit 99\nexit 42\n",
    );
    assert_eq!(run("configured").status.code(), Some(42));
    executable(
        &wrapper.join("bin/treefmt"),
        "#!/bin/sh\necho project-treefmt\n",
    );
    let output = run("configured");
    assert!(output.status.success());
    assert_eq!(output.stdout, b"project-treefmt\n");

    // A source filename alone does not declare a flake formatter. Only a
    // successful evaluation with no formatter permits the legacy fallback.
    let output = run("missing");
    assert!(output.status.success());
    assert_eq!(output.stdout, b"nix-develop\nambient-treefmt\n");
    fs::remove_file(bin.join("treefmt")).unwrap();
    let output = run("missing");
    assert!(output.status.success());
    assert_eq!(output.stdout, b"nix-develop\ncargo-fallback\n");
}
