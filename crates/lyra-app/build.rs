use std::path::Path;

use rune_i18n::codegen::{Options, Pseudo, generate_with};

/// Embeds the translations, and puts Lyra's icon and name into the Windows executable.
fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    let out = std::env::var_os("OUT_DIR").expect("cargo sets OUT_DIR");
    // Debug builds get `en-XA`, English with accents: text without them isn't translatable yet.
    let options = Options::new().with_pseudo(Pseudo::new().with_ar_xb(false));
    generate_with(Path::new("i18n"), Path::new(&out), options).expect("the catalogs in i18n/");
    #[cfg(windows)]
    {
        let icon = "../../packaging/windows/lyra.ico";
        println!("cargo::rerun-if-changed={icon}");
        winresource::WindowsResource::new()
            .set_icon(icon)
            .set("FileDescription", "Lirel")
            .set("ProductName", "Lirel")
            .compile()
            .expect("the resource compiler of the Windows SDK");
    }
}
