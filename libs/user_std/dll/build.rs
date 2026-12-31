#[path = "../abi/bindings.rs"]
mod bindings;

use cbindgen::{Builder, Config, Language};
use serde_json::{Value, from_slice};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    let output = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    if env::var_os("CARGO_CFG_LEEWARD").is_some()
        || env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("leeward")
    {
        let target = env::var("TARGET").unwrap();
        let arch = env::var("CARGO_CFG_TARGET_ARCH").unwrap();
        let metadata = Command::new(env::var_os("CARGO").unwrap())
            .args([
                "metadata",
                "--format-version=1",
                "--offline",
                "--locked",
                "--filter-platform",
                &target,
            ])
            .output()
            .expect("cannot locate the Leeward source");
        assert!(
            metadata.status.success(),
            "{}",
            String::from_utf8_lossy(&metadata.stderr)
        );
        let graph: Value = from_slice(&metadata.stdout).unwrap();
        let manifest = graph["packages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|package| package["name"] == "user_api")
            .and_then(|package| package["manifest_path"].as_str())
            .expect("missing Leeward user_api package");
        let leeward = Path::new(manifest)
            .ancestors()
            .find(|dir| {
                dir.join("third_party/mimalloc-v2/include/mimalloc.h")
                    .is_file()
            })
            .expect("the Leeward checkout does not contain mimalloc v2");
        let mimalloc = leeward.join("third_party/mimalloc-v2");
        let support = leeward.join("kernel/c");
        let object = output.join("mimalloc.obj");

        println!("cargo::rerun-if-changed=src/heap.rs");
        println!("cargo::rerun-if-changed=src/mimalloc.c");
        println!("cargo::rerun-if-changed={}", mimalloc.display());
        println!("cargo::rerun-if-changed={}", support.display());
        println!("cargo::rerun-if-env-changed=CLANG");
        let license = fs::read_to_string(mimalloc.join("LICENSE")).unwrap();
        Builder::new()
            .with_language(Language::C)
            .with_no_includes()
            .with_src("src/heap.rs")
            .include_item("Platform")
            .with_trailer(format!("const char mimalloc_license[] = {license:?};"))
            .generate()
            .expect("cannot generate the mimalloc platform interface")
            .write_to_file(output.join("platform.h"));
        let status = Command::new(env::var_os("CLANG").unwrap_or_else(|| "clang".into()))
            .arg(format!("--target={arch}-pc-windows-msvc"))
            .args([
                "-std=c11",
                "-O2",
                "-ffreestanding",
                "-funwind-tables",
                "-fno-stack-protector",
                "-ffunction-sections",
                "-fdata-sections",
            ])
            .args([
                "-U_WIN32",
                "-U_WIN64",
                "-U_MSC_VER",
                "-U_MSC_FULL_VER",
                "-U_MSC_BUILD",
            ])
            .arg("-I")
            .arg(&output)
            .arg("-I")
            .arg(support.join("include"))
            .arg("-I")
            .arg(support.join("arch").join(arch))
            .arg("-I")
            .arg(support)
            .arg("-I")
            .arg(mimalloc.join("include"))
            .arg("-I")
            .arg(mimalloc.join("src"))
            .args(["-c", "src/mimalloc.c", "-o"])
            .arg(&object)
            .status()
            .expect("cannot run clang for mimalloc");
        assert!(status.success(), "cannot compile mimalloc for {target}");
        println!("cargo::rustc-link-arg-cdylib={}", object.display());
        println!("cargo::rustc-link-arg-cdylib=/include:_tls_used");
        println!("cargo::rustc-link-arg-cdylib=/include:mimalloc_license");
        println!("cargo::rustc-link-arg-cdylib=/noentry");
    }

    println!("cargo::rerun-if-changed=../abi/src/lib.rs");
    let imports = bindings::generate(Path::new("src"), false);
    let mut config = Config {
        usize_is_size_t: true,
        ..Config::default()
    };
    config.export.renaming_overrides_prefixing = true;
    Builder::new()
        .with_config(config)
        .with_language(Language::C)
        .with_cpp_compat(true)
        .with_pragma_once(true)
        .with_no_includes()
        .with_sys_include("user_api.h")
        .with_src("../abi/src/lib.rs")
        .with_src(imports)
        .with_item_prefix("LEEWARD_")
        .rename_item("FileMetadata", "FileMetadata")
        .rename_item("LaunchedProcess", "LaunchedProcess")
        .rename_item("QueueLayout", "QueueLayout")
        .rename_item("ServiceInfo", "ServiceInfo")
        .rename_item("SessionInfo", "SessionInfo")
        .rename_item("ProcessExitStatus", "ProcessExitStatus")
        .rename_item("ExceptionRecord", "ExceptionRecord")
        .rename_item("ExceptionContext", "ExceptionContext")
        .with_trailer(
            "#ifdef __cplusplus\nextern \"C\"\n#endif\nconst ProcessStartup *process_startup(void);",
        )
        .generate()
        .expect("cannot generate user_std.h")
        .write_to_file(output.join("user_std.h"));
}
