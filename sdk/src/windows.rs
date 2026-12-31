use crate::{copy_tree, run};
use std::fmt::Write;
use std::fs;
use std::path::Path;
use std::process::Command;
use uuid::Uuid;

fn wix_payload(xml: &mut String, root: &Path, folder: &Path, family: Uuid) {
    let mut entries = fs::read_dir(folder)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect::<Vec<_>>();
    entries.sort();
    if folder != root {
        let relative = folder.strip_prefix(root).unwrap().to_str().unwrap();
        let guid = Uuid::new_v5(&family, relative.as_bytes());
        let id = guid.simple();
        let name = folder
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .replace('&', "&amp;");
        writeln!(xml, r#"<Directory Id="D{id}" Name="{name}">"#).unwrap();
        writeln!(
            xml,
            r#"<Component Id="C{id}" Guid="{guid}" Feature="Core">"#
        )
        .unwrap();
        writeln!(xml, r#"<RegistryValue Root="HKCU" Key="$(var.Key)\Components" Name="D{id}" Value="1" Type="integer" KeyPath="yes"/>"#).unwrap();
        writeln!(xml, r#"<RemoveFolder Id="R{id}" On="uninstall"/>"#).unwrap();
        for path in entries.iter().filter(|path| path.is_file()) {
            let file = path
                .strip_prefix(root)
                .unwrap()
                .to_str()
                .unwrap()
                .replace('&', "&amp;");
            writeln!(xml, r#"<File Source="$(env.SDK_STAGE)\{file}"/>"#).unwrap();
        }
        xml.push_str("</Component>\n");
    }
    for path in entries.iter().filter(|path| path.is_dir()) {
        wix_payload(xml, root, path, family);
    }
    if folder != root {
        xml.push_str("</Directory>\n");
    }
}

pub fn package(root: &Path, installer: &Path) {
    let version = env!("CARGO_PKG_VERSION");
    let major = env!("CARGO_PKG_VERSION_MAJOR");
    let support = root.join("build").join(major);
    let visualstudio = support.join("visualstudio");
    for name in ["Application Type", "rules"] {
        copy_tree(
            &Path::new("visualstudio").join(name),
            &visualstudio.join(name),
        );
    }
    fs::copy(
        "visualstudio/Windward.Platform.props",
        visualstudio.join("Windward.Platform.props"),
    )
    .unwrap();
    let platforms = visualstudio.join("Application Type/Windward/1.0/Platforms");
    for arch in ["x64", "ARM64"] {
        copy_tree(Path::new("visualstudio/platform"), &platforms.join(arch));
    }
    let templates = visualstudio.join("templates");
    let project = include_str!("../visualstudio/templates/Project.vcxproj");
    let template = include_str!("../visualstudio/templates/Project.vstemplate");
    let library = include_str!("../user_library.in").replace("@LIBRARY_NAME@", "$safeprojectname$");
    for (id, language, extension, kind) in [
        ("C", "C", "c", "Application"),
        ("Cpp", "C++", "cpp", "Application"),
        ("CDynamicLibrary", "C", "c", "DynamicLibrary"),
        ("CppDynamicLibrary", "C++", "cpp", "DynamicLibrary"),
        ("CStaticLibrary", "C", "c", "StaticLibrary"),
        ("CppStaticLibrary", "C++", "cpp", "StaticLibrary"),
        ("Utility", "", "", "Utility"),
    ] {
        let folder = templates.join(id);
        fs::create_dir_all(&folder).unwrap();
        let (title, tag, description) = match kind {
            "Application" => (
                format!("{language} Application"),
                "console",
                "Build a Windward user_std application for x64 or ARM64.",
            ),
            "DynamicLibrary" => (
                format!("{language} Dynamic Library"),
                "library",
                "Build a Windward DLL and its import library for x64 or ARM64.",
            ),
            "StaticLibrary" => (
                format!("{language} Static Library"),
                "library",
                "Build a static library for Windward on x64 or ARM64.",
            ),
            _ => (
                String::from("Utility"),
                "utility",
                "Run custom build commands and build referenced projects.",
            ),
        };
        let mut sources = String::new();
        let mut item = String::new();
        if kind != "Utility" {
            let name = if kind == "Application" {
                "main"
            } else {
                "library"
            };
            let file = format!("{name}.{extension}");
            let contents = if kind == "Application" {
                include_str!("../user_main.in")
            } else {
                &library
            };
            fs::write(folder.join(&file), contents).unwrap();
            sources = format!(r#"<ItemGroup><ClCompile Include="{file}" /></ItemGroup>"#);
            item = format!(r#"<ProjectItem ReplaceParameters="true">{file}</ProjectItem>"#);
        }
        fs::write(
            folder.join("Project.vcxproj"),
            project
                .replace("@TYPE@", kind)
                .replace("@SOURCES@", &sources),
        )
        .unwrap();
        fs::write(
            folder.join("Project.vstemplate"),
            template
                .replace("@TITLE@", &title)
                .replace("@DESCRIPTION@", description)
                .replace("@ID@", id)
                .replace("@TYPE@", kind)
                .replace("@TAG@", tag)
                .replace("@PROJECT_ITEM@", &item),
        )
        .unwrap();
    }

    let inputs = installer.with_file_name("windward-msi");
    let templates = inputs.join("templates");
    fs::create_dir_all(&templates).unwrap();
    let product = Uuid::new_v5(
        &Uuid::NAMESPACE_DNS,
        format!("windward.sdk.windows.x64.{version}").as_bytes(),
    );
    let family = Uuid::new_v5(
        &Uuid::NAMESPACE_DNS,
        format!("windward.sdk.windows.x64.major.{major}").as_bytes(),
    );
    let mut xml = String::from("<Include xmlns=\"http://wixtoolset.org/schemas/v4/wxs\">\n");
    fs::write(
        support.join("Windward.props"),
        include_str!("../windows/Windward.props.in").replace("@MAJOR@", major),
    )
    .unwrap();
    wix_payload(&mut xml, root, root, family);
    xml.push_str("</Include>\n");
    fs::write(inputs.join("payload.wxi"), xml).unwrap();
    let license = fs::read_to_string(support.join("licenses/LICENSE"))
        .unwrap()
        .replace('\\', "\\\\")
        .replace('{', "\\{")
        .replace('}', "\\}")
        .replace('\n', "\\par\n");
    fs::write(
        inputs.join("license.rtf"),
        format!(r"{{\rtf1\ansi {license}}}"),
    )
    .unwrap();
    run(Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-File",
            "windows/package.ps1",
        ])
        .env("SDK_STAGE", root)
        .env("SDK_MAJOR", major)
        .env("SDK_TEMPLATES", &templates)
        .env("SDK_ARCHIVE", installer.with_extension("zip")));
    let mut ids = fs::read_dir(support.join("visualstudio/templates"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect::<Vec<_>>();
    ids.sort();
    for year in [2022, 2026] {
        let mut xml = String::from("<Include xmlns=\"http://wixtoolset.org/schemas/v4/wxs\">\n");
        for id in &ids {
            let guid = Uuid::new_v5(
                &Uuid::NAMESPACE_DNS,
                format!("windward.sdk.vs.{year}.template.{id}").as_bytes(),
            );
            writeln!(xml, r#"<Component Id="Template{year}{id}" Guid="{guid}" Feature="VS{year}">
  <RegistryValue Root="HKCU" Key="Software\Windward\VisualStudio\{year}\Templates" Name="{id}" Value="1" Type="integer" KeyPath="yes" />
  <File Id="Zip{year}{id}" Source="$(env.SDK_TEMPLATES)\Windward-{id}.zip" />
</Component>"#).unwrap();
        }
        xml.push_str("</Include>\n");
        fs::write(inputs.join(format!("templates-{year}.wxi")), xml).unwrap();
    }
    run(Command::new("dotnet")
        .args([
            "build",
            "windows/Windward.wixproj",
            "-c",
            "Release",
            "--nologo",
            "-o",
        ])
        .arg(&inputs)
        .arg(format!(
            "-p:BaseIntermediateOutputPath={}\\",
            inputs.join("obj").display()
        ))
        .env("SDK_STAGE", root)
        .env("SDK_INPUTS", &inputs)
        .env("SDK_TEMPLATES", &templates)
        .env("SDK_PRODUCT", product.to_string())
        .env("SDK_UPGRADE", family.to_string())
        .env(
            "SDK_CATALOG_GUID",
            Uuid::new_v5(&family, b"catalog").to_string(),
        )
        .env("SDK_MAJOR", major)
        .env("SDK_VERSION", version)
        .env("SDK_MSI_VERSION", version.split(['-', '+']).next().unwrap())
        .env("SDK_VARIABLE", format!("WINDWARD_SDK_{major}")));
    fs::copy(inputs.join("Windward.msi"), installer).unwrap();
}
