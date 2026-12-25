use std::{collections::HashMap, env, path::PathBuf};

fn main() {
    let material = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap())
        .join("libs/material-1.1.0/material.slint");
    let config = slint_build::CompilerConfiguration::new()
        .with_library_paths(HashMap::from([("material".into(), material)]))
        .embed_resources(slint_build::EmbedResourcesKind::EmbedFiles);
    slint_build::compile_with_config("ui/app.slint", config).unwrap();

    if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("ios") {
        println!("cargo:rerun-if-changed=ios/DocumentPicker.m");
        cc::Build::new()
            .file("ios/DocumentPicker.m")
            .flag("-fobjc-arc")
            .flag("-fblocks")
            .compile("document_picker");
        for framework in ["Foundation", "UIKit", "UniformTypeIdentifiers"] {
            println!("cargo:rustc-link-lib=framework={framework}");
        }
    }
}
