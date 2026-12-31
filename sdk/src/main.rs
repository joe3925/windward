#[cfg(windows)]
mod windows;

use serde_json::{Value, from_slice, json};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
#[cfg(windows)]
use windows::package;

fn run(command: &mut Command) {
    let status = command
        .status()
        .unwrap_or_else(|e| panic!("Cannot run {command:?}: {e}"));
    assert!(status.success(), "{command:?} failed with {status}");
}

fn copy_tree(source: &Path, target: &Path) {
    fs::create_dir_all(target).unwrap();
    for entry in fs::read_dir(source).unwrap_or_else(|e| panic!("{}: {e}", source.display())) {
        let entry = entry.unwrap();
        let path = entry.path();
        let dest = target.join(entry.file_name());
        if path.is_dir() {
            copy_tree(&path, &dest);
        } else if matches!(
            path.extension().and_then(|s| s.to_str()),
            Some("ini" | "pc" | "cmake" | "props")
        ) {
            let text = fs::read_to_string(&path)
                .unwrap()
                .replace("@MAJOR@", env!("CARGO_PKG_VERSION_MAJOR"))
                .replace("@VERSION@", env!("CARGO_PKG_VERSION"));
            fs::write(dest, text).unwrap();
        } else {
            fs::copy(&path, dest).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        }
    }
}

fn main() {
    let host = match (env::consts::OS, env::consts::ARCH) {
        ("windows", "x86_64") => "x86_64-pc-windows-msvc",
        ("macos", "aarch64") => "aarch64-apple-darwin",
        _ => panic!("Build the installer on Windows x64 or macOS Apple Silicon"),
    };
    env::set_current_dir(env!("CARGO_MANIFEST_DIR")).unwrap();
    let windows = cfg!(windows);
    let version = env!("CARGO_PKG_VERSION");
    let major = env!("CARGO_PKG_VERSION_MAJOR");
    let executable = env::current_exe().unwrap();
    let profile = executable.parent().unwrap();
    let root = profile.join("windward-sdk");
    let suffix = if windows {
        "windows-x64.msi"
    } else {
        "macos-arm64.pkg"
    };
    let installer = profile.join(format!("WindwardSDK-{version}-{suffix}"));
    let api = if let Some(path) = env::var_os("LEEWARD_SDK_ROOT") {
        PathBuf::from(path)
    } else {
        let checkout = env::var_os("LEEWARD_SOURCE")
            .map(PathBuf::from)
            .or_else(|| ["../../leeward", "../../rustOS"].into_iter()
                .map(PathBuf::from)
                .find(|root| root.join("libs/user/sdk/Cargo.toml").is_file()))
            .expect("Set LEEWARD_SOURCE to the Leeward checkout or LEEWARD_SDK_ROOT to the portable SDK");
        let out = profile.join("leeward");
        let mut cargo = Command::new(env!("CARGO"));
        cargo
            .current_dir(checkout.join("libs/user/sdk"))
            .args([
                "build",
                "--release",
                "--no-default-features",
                "--target-dir",
            ])
            .arg(&out);
        if let Some(llvm) = env::var_os("WINDWARD_LLVM_BIN") {
            cargo.env("LEEWARD_LLVM_BIN", llvm);
        }
        run(&mut cargo);
        out.join("release/leeward-sdk")
    };
    let api_major = "0";
    let api_build = api.join("build").join(api_major);
    let api_bin = api.join("bin").join(api_major);
    let driver = api_bin
        .join("leeward-cc")
        .with_extension(env::consts::EXE_EXTENSION);
    assert!(
        api_build.join("targets/cargo.toml").is_file() && driver.is_file(),
        "The Leeward SDK at {} does not support runtime selection",
        api.display()
    );
    let includes = root.join("Include").join(major);
    let tools = root.join("bin").join(major);
    let support = root.join("build").join(major);
    let libs = root.join("Lib").join(major).join("um");
    if root.exists() {
        let path = root.canonicalize().unwrap();
        assert_eq!(path, profile.canonicalize().unwrap().join("windward-sdk"));
        assert!(
            profile.join(".windward-staging").is_file(),
            "Unrecognized SDK staging directory"
        );
        fs::remove_dir_all(&path).unwrap();
    }
    fs::create_dir_all(&root).unwrap();
    fs::write(profile.join(".windward-staging"), version).unwrap();
    copy_tree(&api.join("Include").join(api_major), &includes);
    copy_tree(&api.join("Lib").join(api_major).join("um"), &libs);
    copy_tree(&api_build.join("targets"), &support.join("targets"));
    copy_tree(Path::new("integration"), &support);
    copy_tree(&api_build.join("licenses"), &support.join("licenses"));
    fs::create_dir_all(includes.join("std")).unwrap();
    fs::create_dir_all(&tools).unwrap();
    if windows {
        copy_tree(&api_bin.join("llvm"), &tools.join("llvm"));
    }
    for name in [
        "windward-cc",
        "windward-c++",
        "windward-ar",
        "windward-cargo",
        "leeward-ld",
    ] {
        fs::copy(
            &driver,
            tools.join(name).with_extension(env::consts::EXE_EXTENSION),
        )
        .unwrap();
    }
    let clang = env::var_os("CLANG")
        .map(PathBuf::from)
        .or_else(|| env::var_os("WINDWARD_LLVM_BIN").map(|dir| PathBuf::from(dir).join("clang")))
        .unwrap_or_else(|| {
            if windows {
                "clang".into()
            } else {
                "/opt/homebrew/opt/llvm/bin/clang".into()
            }
        });
    for (arch, target) in [
        ("x64", "x86_64-pc-windows-msvc"),
        ("arm64", "aarch64-pc-windows-msvc"),
    ] {
        let build = Command::new(env!("CARGO"))
            .current_dir("..")
            .env("CLANG", &clang)
            .args([
                "leeward-build",
                "-p",
                "windward_user_std",
                "--release",
                "--locked",
                "--target",
                target,
                "--message-format=json-render-diagnostics",
            ])
            .stderr(Stdio::inherit())
            .output()
            .expect("Cannot build the standard library");
        assert!(build.status.success(), "Cannot build Windward for {arch}");
        let mut header = None;
        let mut dll = None;
        for line in build
            .stdout
            .split(|byte| *byte == b'\n')
            .filter(|line| !line.is_empty())
        {
            let message: Value = from_slice(line).unwrap();
            if let Some(path) = message["out_dir"].as_str() {
                let file = Path::new(path).join("user_std.h");
                if file.is_file() {
                    header = Some(file);
                }
            }
            if let Some(files) = message["filenames"].as_array() {
                for path in files.iter().filter_map(Value::as_str).map(PathBuf::from) {
                    if path.ends_with("user_std.dll") {
                        dll = Some(path);
                    }
                }
            }
        }
        let dest = libs.join(arch);
        fs::copy(
            dll.expect("Missing user_std.dll").with_extension("dll.lib"),
            dest.join("user_std.lib"),
        )
        .unwrap();
        let contents = fs::read(header.expect("Missing user_std.h")).unwrap();
        let header = includes.join("std/user_std.h");
        if header.exists() {
            assert_eq!(fs::read(header).unwrap(), contents, "Target headers differ");
        } else {
            fs::write(header, contents).unwrap();
        }
        let object = profile.join(format!("user_start-{arch}.obj"));
        run(Command::new(
            tools
                .join("windward-cc")
                .with_extension(env::consts::EXE_EXTENSION),
        )
        .args([
            "--arch",
            arch,
            "--runtime",
            "api",
            "-std=c11",
            "-O2",
            "-funwind-tables",
            "-Werror",
            "-I",
        ])
        .arg(includes.join("std"))
        .args(["-c", "../libs/user_rt/c/startup.c", "-o"])
        .arg(&object));
        run(Command::new(
            tools
                .join("windward-ar")
                .with_extension(env::consts::EXE_EXTENSION),
        )
        .arg("rcs")
        .arg(dest.join("user_rt.lib"))
        .arg(object));
    }
    let info = json!({
        "name": "Windward SDK",
        "version": version,
        "host": host,
        "targets": ["x64", "arm64"],
        "runtimes": ["api", "std"],
        "defaultRuntime": "std",
    });
    fs::write(support.join("sdk.json"), info.to_string()).unwrap();
    #[cfg(windows)]
    package(&root, &installer);
    #[cfg(target_os = "macos")]
    {
        run(Command::new("/bin/bash")
            .arg("macos/package.sh")
            .arg(&root)
            .arg(version)
            .arg(&installer));
    }
    println!("Built {}", installer.display());
    #[cfg(windows)]
    println!("Built {}", installer.with_extension("zip").display());
}
