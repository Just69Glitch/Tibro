//! Makes the texts of `locales/` ready for the windows (`texts.slint`) and for the code (`texts.rs`).
use serde_json::Value;
use std::{collections::BTreeMap, fmt::Write as _, path::Path};

const PLURAL: [&str; 6] = ["ZERO", "ONE", "TWO", "FEW", "MANY", "OTHER"];

/// One text in every language, in the order of the languages. Without plural forms it has one, "".
type Forms = BTreeMap<String, String>;
/// By the whole key, such as `SETTINGS.GENERAL.THEME`.
type Texts = BTreeMap<String, Forms>;

fn read(path: &str) -> Value {
    println!("cargo:rerun-if-changed={path}");
    let text = std::fs::read_to_string(path).unwrap_or_else(|e| panic!("{path}: {e}"));
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("{path}: {e}"))
}
fn flatten(path: &str, key: &str, value: &Value, texts: &mut Texts) {
    let text = |value: &Value| value.as_str().map(str::to_owned);
    match value {
        Value::String(one) => {
            texts.insert(key.into(), [(String::new(), one.clone())].into());
        }
        Value::Object(all) if all.contains_key("OTHER") => {
            let forms = all.iter().map(|(form, value)| {
                assert!(
                    PLURAL.contains(&form.as_str()),
                    "{path}: {key}.{form} is no plural form"
                );
                let value =
                    text(value).unwrap_or_else(|| panic!("{path}: {key}.{form} is no text"));
                (form.clone(), value)
            });
            texts.insert(key.into(), forms.collect());
        }
        Value::Object(all) => {
            for (name, value) in all {
                let usual = |c: char| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_';
                assert!(name.chars().all(usual), "{path}: {key}.{name} is no key");
                let dot = if key.is_empty() { "" } else { "." };
                flatten(path, &format!("{key}{dot}{name}"), value, texts);
            }
        }
        _ => panic!("{path}: {key} is no text"),
    }
}
/// A text in pieces: what is written, and the numbers of its `!{0}`.
fn pieces(text: &str) -> Vec<Result<&str, usize>> {
    let mut found = Vec::new();
    for (index, piece) in text.split("!{").enumerate() {
        match piece.split_once('}') {
            Some((number, rest)) if index > 0 => {
                found.push(Err(number
                    .parse()
                    .unwrap_or_else(|_| panic!("{text}: !{{{number}"))));
                found.push(Ok(rest));
            }
            _ => found.push(Ok(piece)),
        }
    }
    found
}
/// How many values a text takes.
fn values(text: &str) -> usize {
    let numbers = pieces(text).into_iter().filter_map(Result::err);
    numbers.max().map_or(0, |most| most + 1)
}
/// As Slint writes it, with the values `a0`, `a1`...
fn slint(text: &str) -> String {
    let parts = pieces(text).into_iter().filter(|piece| *piece != Ok(""));
    let parts: Vec<_> = parts
        .map(|piece| match piece {
            Ok(text) => format!(
                "\"{}\"",
                text.replace('\\', "\\\\")
                    .replace('"', "\\\"")
                    .replace('\n', "\\n")
            ),
            Err(number) => format!("a{number}"),
        })
        .collect();
    if parts.is_empty() {
        "\"\"".into()
    } else {
        parts.join(" + ")
    }
}
/// The names after `T.` in the windows.
fn used(directory: &Path) -> BTreeMap<String, String> {
    let mut names = BTreeMap::new();
    for entry in std::fs::read_dir(directory).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_some_and(|e| e == "slint") {
            let text = std::fs::read_to_string(&path).unwrap();
            for (at, _) in text.match_indices("T.") {
                if !text[..at].ends_with(|c: char| c.is_alphanumeric() || c == '-' || c == '_') {
                    let name = &text[at + 2..];
                    let end = name.find(|c: char| !c.is_ascii_alphanumeric() && c != '-');
                    names.insert(
                        name[..end.unwrap_or(name.len())].into(),
                        path.display().to_string(),
                    );
                }
            }
        }
    }
    names
}

// Display bundled SDK versions, not the versions of the Rust bindings.
// Package creation checks these pins against the SDK's own inventory.
fn component_versions() -> String {
    let mut output = String::from("export global BuildInfo {\n");
    let mut add = |name: &str, version: &str| {
        writeln!(
            output,
            "    out property <string> {name}: {};",
            slint(version)
        )
        .unwrap();
    };
    let sdk = read("sdk-versions.json");
    for (name, package) in [
        ("gstreamer", "gstreamer-1.0"),
        ("ffmpeg", "ffmpeg"),
        ("libass", "libass"),
    ] {
        add(name, sdk[package].as_str().expect("SDK version"));
    }
    // Each of these libraries has one resolved version in the workspace.
    let lock = include_str!("../../Cargo.lock").replace("\r\n", "\n");
    for (property, package) in [("ui", "slint"), ("gpu", "wgpu"), ("vector", "femtovg")] {
        let prefix = format!("[[package]]\nname = \"{package}\"\nversion = \"");
        let mut versions = lock.match_indices(&prefix);
        let (start, _) = versions.next().expect("missing UI package in Cargo.lock");
        assert!(versions.next().is_none(), "ambiguous {package} version");
        let (version, _) = lock[start + prefix.len()..].split_once('"').unwrap();
        add(property, version);
    }
    output + "}\n"
}

fn main() {
    println!("cargo:rerun-if-changed=ui");
    let list = read("locales/locales.json");
    let first = list["default"].as_str().expect("the default language");
    let mut languages: Vec<_> =
        (list["locales"].as_object().expect("the languages").iter()).collect();
    languages.sort_by_key(|(code, _)| (*code != first, *code));
    let all: Vec<Texts> = (languages.iter())
        .map(|(code, _)| {
            let (path, mut texts) = (format!("locales/{code}.json"), Texts::new());
            flatten(&path, "", &read(&path), &mut texts);
            texts
        })
        .collect();

    // Every language has the same texts with the same values, or nothing is built.
    let mut wrong = Vec::new();
    for ((code, _), texts) in languages.iter().zip(&all) {
        let plural = |forms: &Forms| forms.contains_key("OTHER");
        let whole = |forms: &Forms| values(forms.get("OTHER").or(forms.get("")).unwrap());
        wrong.extend(
            (all[0].keys())
                .filter(|k| !texts.contains_key(*k))
                .map(|k| format!("{code}: {k} is missing")),
        );
        for (key, forms) in texts {
            match all[0].get(key) {
                None => wrong.push(format!("{code}: {key} is not in {first}")),
                Some(other) if plural(other) != plural(forms) => {
                    wrong.push(format!(
                        "{code}: {key} has plural forms in one language only"
                    ));
                }
                Some(other) if whole(other) != whole(forms) => {
                    wrong.push(format!("{code}: {key} takes other values than in {first}"));
                }
                _ => {}
            }
            if forms.values().any(|text| values(text) > whole(forms)) {
                wrong.push(format!(
                    "{code}: a form of {key} takes more values than OTHER"
                ));
            }
        }
    }

    let (mut window, mut code) = (String::new(), String::new());
    let flag = |language: &Value| language["dir"] == "rtl";
    let label = |language: &Value| language["label"].as_str().expect("a label").to_owned();
    let listed: Vec<_> = (languages.iter())
        .map(|(code, l)| (code.as_str(), label(l), flag(l)))
        .collect();
    writeln!(code, "/// Code, own name, written from right to left.\npub const LANGUAGES: &[(&str, &str, bool)] = &{listed:?};").unwrap();
    writeln!(code, "/// By key, and by `KEY.FORM` where a number decides.\npub static TEXTS: &[(&str, [&str; {}])] = &[", all.len()).unwrap();
    for (key, forms) in &all[0] {
        // A form that one language has no use for is its usual one there.
        let needed = PLURAL.iter().copied().filter(|form| {
            all.iter()
                .any(|t| t.get(key).is_some_and(|f| f.contains_key(*form)))
        });
        let needed: Vec<&str> = if forms.contains_key("") {
            vec![""]
        } else {
            needed.collect()
        };
        let mut rows: Vec<_> = needed
            .iter()
            .map(|form| {
                let dot = if form.is_empty() { "" } else { "." };
                let texts: Vec<_> = (all.iter())
                    .filter_map(|t| t.get(key))
                    .map(|f| f.get(*form).or(f.get("OTHER")).unwrap())
                    .collect();
                format!("    (\"{key}{dot}{form}\", {texts:?}),")
            })
            .collect();
        rows.sort();
        writeln!(code, "{}", rows.join("\n")).unwrap();
    }
    writeln!(
        code,
        "];\n/// The texts as messages, see `words.rs`.\n#[allow(dead_code)]\npub mod key {{"
    )
    .unwrap();
    for key in all[0].keys() {
        writeln!(
            code,
            "    pub const {}: &str = \"\\u{{2}}{key}\\u{{3}}\";",
            key.replace('.', "_")
        )
        .unwrap();
    }
    code += "}\n";

    let names: Vec<_> = languages
        .iter()
        .map(|(_, l)| format!("{:?}", label(l)))
        .collect();
    let rtl: Vec<_> = (languages.iter().enumerate())
        .filter(|(_, (_, l))| flag(l))
        .map(|(i, _)| format!("self.language == {i}"))
        .collect();
    window += "// Made by build.rs from locales/. The texts of the windows, in the language of the window.\nexport global T {\n";
    window += "    in property <int> language;\n    // 0 to 5: zero, one, two, few, many, other.\n";
    window += "    pure callback plural(language: int, number: int) -> int;\n    plural(language, number) => { 5 }\n";
    writeln!(
        window,
        "    out property <bool> rtl: {};",
        if rtl.is_empty() {
            "false".into()
        } else {
            rtl.join(" || ")
        }
    )
    .unwrap();
    // The choice in the settings. Its first place stands for no choice.
    writeln!(
        window,
        "    out property <[string]> languages: [root.settings-general-follow-device, {}];",
        names.join(", ")
    )
    .unwrap();
    // `texts` for the first language stands last, for a language that does not exist.
    let choose = |texts: Vec<String>, name: &str| {
        let mut all = String::new();
        for (index, text) in texts.iter().enumerate().skip(1) {
            write!(all, "{name} == {index} ? {text} : ").unwrap();
        }
        all + &texts[0]
    };
    let wanted = used(Path::new("ui"));
    let mut made = vec![
        "language".to_owned(),
        "rtl".into(),
        "languages".into(),
        "plural".into(),
    ];
    for (key, forms) in &all[0] {
        let name = key.to_lowercase().replace(['.', '_'], "-");
        if made.contains(&name) {
            wrong.push(format!("{key} has the same name as another one"));
        }
        made.push(name.clone());
        if !wanted.contains_key(&name) || !all.iter().all(|texts| texts.contains_key(key)) {
            continue;
        }
        let plural = forms.contains_key("OTHER");
        let texts = (all.iter().map(|texts| {
            let forms = &texts[key];
            if !plural {
                return slint(&forms[""]);
            }
            let mut text = String::from("(");
            for (index, form) in PLURAL.iter().enumerate() {
                if let (Some(own), true) = (forms.get(*form), *form != "OTHER") {
                    write!(text, "form == {index} ? {} : ", slint(own)).unwrap();
                }
            }
            text + &slint(&forms["OTHER"]) + ")"
        }))
        .collect();
        let count = forms.values().map(|text| values(text)).max().unwrap();
        if plural {
            let values: String = (1..count).map(|i| format!(", a{i}: string")).collect();
            writeln!(window, "    public pure function {name}(a0: int{values}) -> string {{ let form = root.plural(root.language, a0); {} }}", choose(texts, "root.language")).unwrap();
        } else if count > 0 {
            let values: Vec<_> = (0..count).map(|i| format!("a{i}: string")).collect();
            writeln!(
                window,
                "    public pure function {name}({}) -> string {{ {} }}",
                values.join(", "),
                choose(texts, "root.language")
            )
            .unwrap();
        } else {
            writeln!(
                window,
                "    out property <string> {name}: {};",
                choose(texts, "root.language")
            )
            .unwrap();
        }
    }
    window = window.replace("self.language", "root.language") + "}\n";
    window += &component_versions();
    wrong.extend(
        wanted
            .iter()
            .filter(|(name, _)| !made.contains(name))
            .map(|(name, file)| format!("{file}: T.{name} has no text in locales/")),
    );
    assert!(wrong.is_empty(), "\n\n{}\n\n", wrong.join("\n"));

    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    // Slint reports its imports to Cargo, including our own generated texts.slint.
    // Rewriting identical bytes would make that input newer than this build on every run.
    for (name, contents) in [("texts.rs", code), ("texts.slint", window)] {
        let path = out.join(name);
        if std::fs::read(&path).as_deref().ok() != Some(contents.as_bytes()) {
            std::fs::write(path, contents).unwrap();
        }
    }
    let config = slint_build::CompilerConfiguration::new().with_include_paths(vec![out]);
    slint_build::compile_with_config("ui/player.slint", config)
        .expect("compile native player scene");
}
