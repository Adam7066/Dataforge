//! rust-i18n embeds `locales/` into the crate without telling cargo, so a
//! changed translation would not rebuild it.

fn main() {
    println!("cargo:rerun-if-changed=locales");
}
