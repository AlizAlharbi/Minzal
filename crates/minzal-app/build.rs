/// Marks where values stand in the Arabic texts, so that Latin names and numbers
/// do not mix up the order of the words around them. The marks are invisible,
/// which is why the file in `lang` does not have them.
fn prepare_translations() -> std::path::PathBuf {
    let name = "ar/LC_MESSAGES/minzal-app.po";
    let from = std::path::Path::new("lang").join(name);
    let folder = std::path::PathBuf::from(std::env::var_os("OUT_DIR").expect("set by Cargo")).join("lang");
    let text = std::fs::read_to_string(&from).expect("the translations are there");
    let mut out = String::new();
    for line in text.lines() {
        match line.split_once('"').filter(|(key, _)| key.starts_with("msgstr")) {
            Some((key, rest)) if rest.starts_with(|c: char| c == '{' || c.is_ascii_digit() || (c.is_ascii_alphabetic() && rest != "rtl\"")) => {
                out += &format!("{key}\"\u{200f}{}", rest.replace('{', "\u{2068}{").replace('}', "}\u{2069}"));
            }
            Some((key, rest)) => out += &format!("{key}\"{}", rest.replace('{', "\u{2068}{").replace('}', "}\u{2069}")),
            None => out += line,
        }
        out.push('\n');
    }
    let to = folder.join(name);
    std::fs::create_dir_all(to.parent().expect("it has folders")).expect("the output folder can be written to");
    std::fs::write(&to, out).expect("the output folder can be written to");
    println!("cargo::rerun-if-changed=lang");
    folder
}

fn main() {
    let config = slint_build::CompilerConfiguration::new()
        .with_style("fluent".into())
        .with_default_translation_context(slint_build::DefaultTranslationContext::None)
        .with_bundled_translations(prepare_translations());
    slint_build::compile_with_config("ui/app.slint", config).expect("the window definition is valid");
    // Icon, version details and manifest. Uses rc.exe with Microsoft's tools
    // and windres with MinGW. Does nothing for other systems.
    let text = std::fs::read_to_string("windows/minzal.rc").expect("the Windows resources are there");
    let version = env!("CARGO_PKG_VERSION");
    let folder = format!("{}/windows", env!("CARGO_MANIFEST_DIR")).replace('\\', "/");
    let numbers = format!("{},0", version.replace('.', ","));
    let text = text.replace("@VERSION@", version).replace("@NUMBERS@", &numbers).replace("@FOLDER@", &folder);
    let made = std::path::Path::new(&std::env::var_os("OUT_DIR").expect("set by Cargo")).join("minzal.rc");
    std::fs::write(&made, text).expect("the output folder can be written to");
    for file in ["minzal.rc", "minzal.ico", "minzal.manifest"] {
        println!("cargo::rerun-if-changed=windows/{file}");
    }
    embed_resource::compile(made, embed_resource::NONE).manifest_required().expect("the Windows resources compile");
}
