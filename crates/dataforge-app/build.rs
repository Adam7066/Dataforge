//! On Windows, embed the app icon and version info into `dataforge.exe` so
//! Explorer and the taskbar show them. Other platforms need nothing here.

fn main() {
    // rust-i18n embeds the translations without telling cargo.
    println!("cargo:rerun-if-changed=locales");
    println!("cargo:rerun-if-changed=../../packaging/windows/dataforge.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let mut resource = winresource::WindowsResource::new();
    resource
        .set_icon("../../packaging/windows/dataforge.ico")
        .set("ProductName", "Dataforge")
        .set("FileDescription", "Dataforge");
    if let Err(err) = resource.compile() {
        // A missing resource compiler should not stop the build; the exe
        // just shows the default icon.
        println!("cargo:warning=could not embed the Windows icon: {err}");
    }
}
