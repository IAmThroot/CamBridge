fn main() {
    println!("cargo:rerun-if-changed=assets/icons/cambridge.ico");
    println!("cargo:rerun-if-changed=windows/cambridge_vcam.cpp");
    println!("cargo:rerun-if-changed=windows/cambridge_vcam.def");
    println!("cargo:rerun-if-env-changed=CXX");
    println!("cargo:rerun-if-env-changed=CC");
    if std::env::var_os("CARGO_CFG_WINDOWS").is_some() {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("assets/icons/cambridge.ico");
        if let Err(e) = res.compile() {
            println!("cargo:warning=failed to embed Windows icon: {e}");
        }

        let out_dir = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
        let dll_out = out_dir.join("cambridge_vcam.dll");
        let obj_out = out_dir.join("cambridge_vcam.obj");
        let target =
            std::env::var("TARGET").unwrap_or_else(|_| "x86_64-pc-windows-msvc".to_owned());
        let status = if target.contains("msvc") {
            let mut cmd = match cc::windows_registry::find_tool(&target, "cl.exe") {
                Some(tool) => tool.to_command(),
                None => std::process::Command::new("cl.exe"),
            };
            cmd.args([
                "/nologo",
                "/LD",
                "/O2",
                "/EHsc",
                "/std:c++17",
                &format!("/Fo{}", obj_out.display()),
                &format!("/Fe{}", dll_out.display()),
                "windows/cambridge_vcam.cpp",
                "/link",
                "/DEF:windows/cambridge_vcam.def",
                "ole32.lib",
                "oleaut32.lib",
                "advapi32.lib",
                "user32.lib",
                "strmiids.lib",
            ])
            .status()
        } else {
            let arch =
                std::env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_else(|_| "x86_64".to_owned());
            let compiler =
                std::env::var("CXX").unwrap_or_else(|_| format!("{arch}-w64-mingw32-g++"));
            std::process::Command::new(&compiler)
                .args([
                    "-shared",
                    "-O2",
                    "-std=c++17",
                    "-static",
                    "-static-libgcc",
                    "-static-libstdc++",
                    "windows/cambridge_vcam.cpp",
                    "windows/cambridge_vcam.def",
                    "-o",
                ])
                .arg(&dll_out)
                .args([
                    "-lole32",
                    "-loleaut32",
                    "-ladvapi32",
                    "-luser32",
                    "-lstrmiids",
                    "-luuid",
                ])
                .status()
        };
        match status {
            Ok(s) if s.success() => {}
            Ok(s) => panic!("C++ compiler failed building cambridge_vcam.dll ({s})"),
            Err(e) => panic!("failed to start C++ compiler to build cambridge_vcam.dll: {e}"),
        }
        let len = std::fs::metadata(&dll_out).map(|m| m.len()).unwrap_or(0);
        assert!(
            len > 0,
            "cambridge_vcam.dll was not produced or is empty at {}",
            dll_out.display()
        );
    }
}
