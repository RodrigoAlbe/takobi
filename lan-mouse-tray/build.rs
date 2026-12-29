fn main() {
    const ICO: &str = "../build-aux/lan-mouse.ico";
    println!("cargo::rerun-if-changed={ICO}");
    if std::env::var("CARGO_CFG_TARGET_OS").is_ok_and(|os| os == "windows") {
        winresource::WindowsResource::new()
            .set_icon(ICO)
            .set("ProductName", "Lan Mouse")
            .set("FileDescription", "Lan Mouse")
            // the version of the common controls that has all functions tray-icon uses
            .set_manifest(
                r#"<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
<dependency><dependentAssembly><assemblyIdentity type="win32"
 name="Microsoft.Windows.Common-Controls" version="6.0.0.0" processorArchitecture="*"
 publicKeyToken="6595b64144ccf1df" language="*"/></dependentAssembly></dependency>
</assembly>"#,
            )
            .compile()
            .expect("compile windows resources");
    }
}
