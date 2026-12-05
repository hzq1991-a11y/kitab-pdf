// SPDX-License-Identifier: AGPL-3.0-or-later

//! Embed Kitab's Windows app/document icons and Kitab PDF's version metadata.

fn main() {
    let windows = "../../../spike/kitab/packaging/windows";
    let icons = format!("{windows}/kitab.rc");
    let version = "version.rc";
    println!("cargo:rerun-if-changed={icons}");
    println!("cargo:rerun-if-changed={version}");
    // Track all icon files as well as additions/removals in the resource directory.
    println!("cargo:rerun-if-changed={windows}");

    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        // The upstream RC uses icon filenames relative to its own directory.
        embed_resource::compile(&icons, embed_resource::ParamsIncludeDirs([windows]))
            .manifest_optional()
            .unwrap_or_else(|e| panic!("embedding the icons failed: {e}"));

        let defines = [
            format!("KITAB_PDF_V1={}", env!("CARGO_PKG_VERSION_MAJOR")),
            format!("KITAB_PDF_V2={}", env!("CARGO_PKG_VERSION_MINOR")),
            format!("KITAB_PDF_V3={}", env!("CARGO_PKG_VERSION_PATCH")),
            format!("KITAB_PDF_VERSION=\"{}\"", env!("CARGO_PKG_VERSION")),
        ];
        embed_resource::compile(version, &defines)
            .manifest_optional()
            .unwrap_or_else(|e| panic!("embedding the version failed: {e}"));
    }
}
