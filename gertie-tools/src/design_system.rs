//! Where a project keeps its design system (#51): its tokens (a
//! Tailwind config, CSS custom properties, a theme module) and its
//! components (a library it depends on, shadcn's folder). Found by
//! looking, never guessed: a file counts only when it holds what its
//! name promises, and a project with none gets no answer.

use std::path::Path;

/// Files the walk considers before it stops.
const MAX_FILES: usize = 20_000;

/// Token candidates opened. A design system is a handful of files; past
/// this the names are coincidence.
const MAX_READS: usize = 60;

/// Manifests opened, counted apart: a monorepo's many `package.json`
/// files must not use up the look for its tokens.
const MAX_MANIFESTS: usize = 40;

/// The most of a candidate that is read: past this it is generated.
const MAX_BYTES: u64 = 256 * 1024;

/// Token files named in the answer, at most.
const MAX_TOKENS: usize = 3;

/// Custom properties a stylesheet defines before it reads as tokens
/// rather than one component's own variables.
const MIN_PROPERTIES: usize = 4;

/// Colors a theme module holds before its name is believed.
const MIN_COLORS: usize = 3;

/// Dependencies that are component libraries, and what people call
/// them. A trailing `/` matches the scope.
const LIBRARIES: [(&str, &str); 16] = [
    ("@mui/material", "MUI"),
    ("@chakra-ui/react", "Chakra UI"),
    ("@mantine/core", "Mantine"),
    ("@radix-ui/", "Radix UI"),
    ("radix-ui", "Radix UI"),
    ("@headlessui/", "Headless UI"),
    ("react-aria-components", "React Aria"),
    ("@fluentui/react-components", "Fluent UI"),
    ("antd", "Ant Design"),
    ("react-bootstrap", "React Bootstrap"),
    ("bootstrap", "Bootstrap"),
    ("vuetify", "Vuetify"),
    ("primevue", "PrimeVue"),
    ("element-plus", "Element Plus"),
    ("bits-ui", "Bits UI"),
    ("daisyui", "daisyUI"),
];

/// The same for Cargo.
const CRATES: [(&str, &str); 4] = [
    ("gpui-component", "gpui-component"),
    ("egui", "egui"),
    ("iced", "iced"),
    ("slint", "Slint"),
];

/// "tokens: tailwind.config.ts, src/theme.ts; components: shadcn under
/// src/components/ui, Radix UI", or None when nothing was found.
pub fn describe(root: &Path) -> Option<String> {
    let mut configs: Vec<String> = Vec::new();
    // Found by content: (definitions, path), the richest first.
    let mut tokens: Vec<(usize, String)> = Vec::new();
    let mut components: Vec<String> = Vec::new();
    let mut add_component = |name: String| {
        if !components.contains(&name) {
            components.push(name);
        }
    };
    let (mut reads, mut manifests) = (0, 0);
    for entry in crate::walk::files(root, false).take(MAX_FILES) {
        let Some(relative) = crate::walk::relative(root, entry.path()) else {
            continue;
        };
        let name = relative.rsplit('/').next().unwrap_or(&relative);
        if name.starts_with("tailwind.config.") {
            configs.push(relative);
            continue;
        }
        let Some(kind) = Candidate::of(name) else {
            continue;
        };
        let (opened, most) = match kind {
            Candidate::Stylesheet | Candidate::Theme => (&mut reads, MAX_READS),
            Candidate::Shadcn | Candidate::Npm | Candidate::Cargo => {
                (&mut manifests, MAX_MANIFESTS)
            }
        };
        if *opened == most || entry.metadata().map_or(true, |meta| meta.len() > MAX_BYTES) {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(entry.path()) else {
            continue;
        };
        *opened += 1;
        match kind {
            Candidate::Stylesheet => {
                let defined = custom_properties(&text);
                if defined >= MIN_PROPERTIES || text.contains("@theme") {
                    tokens.push((defined, relative));
                }
            }
            Candidate::Theme => {
                let colors = color_count(&text);
                if colors >= MIN_COLORS {
                    tokens.push((colors, relative));
                }
            }
            Candidate::Shadcn => {
                if let Some(folder) = shadcn_folder(root, &relative, &text) {
                    add_component(format!("shadcn under {folder}"));
                }
            }
            Candidate::Npm => {
                for library in npm_libraries(&text) {
                    add_component(library.to_string());
                }
            }
            Candidate::Cargo => {
                for library in cargo_libraries(&text) {
                    add_component(library.to_string());
                }
            }
        }
    }
    tokens.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    let tokens: Vec<String> = configs
        .into_iter()
        .chain(tokens.into_iter().map(|(_, path)| path))
        .take(MAX_TOKENS)
        .collect();
    let mut parts = Vec::new();
    if !tokens.is_empty() {
        parts.push(format!("tokens: {}", tokens.join(", ")));
    }
    if !components.is_empty() {
        parts.push(format!("components: {}", components.join(", ")));
    }
    // Paths are the repo's words: they go to the model like any other.
    (!parts.is_empty()).then(|| gertie_core::sanitize_untrusted(&parts.join("; "), 400))
}

enum Candidate {
    Stylesheet,
    Theme,
    Shadcn,
    Npm,
    Cargo,
}

impl Candidate {
    fn of(name: &str) -> Option<Self> {
        match name {
            "components.json" => return Some(Self::Shadcn),
            "package.json" => return Some(Self::Npm),
            "Cargo.toml" => return Some(Self::Cargo),
            _ => {}
        }
        let (stem, extension) = name.rsplit_once('.')?;
        if matches!(extension, "css" | "scss" | "less") {
            return (!stem.ends_with(".min")).then_some(Self::Stylesheet);
        }
        let code = matches!(
            extension,
            "ts" | "tsx" | "js" | "jsx" | "mjs" | "json" | "rs" | "swift" | "kt" | "dart" | "xaml"
        );
        let stem = stem.to_lowercase();
        let named = [
            "theme",
            "themes",
            "tokens",
            "design-tokens",
            "design_tokens",
            "designtokens",
            "colors",
            "colours",
            "palette",
        ]
        .contains(&stem.as_str());
        (code && named).then_some(Self::Theme)
    }
}

/// Lines that define a CSS custom property.
fn custom_properties(text: &str) -> usize {
    text.lines()
        .flat_map(|line| line.split([';', '{']))
        .filter(|part| {
            part.trim_start()
                .strip_prefix("--")
                .and_then(|rest| rest.split_once(':'))
                .is_some_and(|(name, _)| {
                    !name.is_empty()
                        && name
                            .trim_end()
                            .chars()
                            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
                })
        })
        .count()
}

fn color_count(text: &str) -> usize {
    static COLOR: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    COLOR
        .get_or_init(|| {
            regex::Regex::new(
                r"#[0-9a-fA-F]{6}\b|#[0-9a-fA-F]{3}\b|0x[0-9a-fA-F]{6,8}\b|\b(rgba?|hsla?|oklch)\(",
            )
            .expect("a valid pattern")
        })
        .find_iter(text)
        .count()
}

/// The folder shadcn's `components.json` puts components in, when it is
/// really there: its `ui` alias (`@/components/ui`), tried beside the
/// file and under its `src`.
fn shadcn_folder(root: &Path, relative: &str, text: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(text).ok()?;
    let aliases = value.get("aliases")?;
    let alias = match aliases.get("ui").and_then(|ui| ui.as_str()) {
        Some(ui) => ui.to_string(),
        None => format!("{}/ui", aliases.get("components")?.as_str()?),
    };
    let under = alias
        .trim_start_matches(['@', '~', '$', '#'])
        .trim_start_matches("lib/")
        .trim_start_matches('/')
        .to_string();
    let base = relative.rsplit_once('/').map_or("", |(base, _)| base);
    ["src/", "", "app/", "src/lib/"]
        .iter()
        .map(|middle| format!("{base}/{middle}{under}"))
        .map(|folder| folder.trim_start_matches('/').to_string())
        .find(|folder| !folder.contains("..") && root.join(folder).is_dir())
}

fn npm_libraries(text: &str) -> Vec<&'static str> {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(text) else {
        return Vec::new();
    };
    let names: Vec<&String> = ["dependencies", "devDependencies", "peerDependencies"]
        .iter()
        .filter_map(|section| value.get(section)?.as_object())
        .flat_map(|section| section.keys())
        .collect();
    LIBRARIES
        .iter()
        .filter(|(package, _)| {
            names.iter().any(|name| {
                name.as_str() == *package || (package.ends_with('/') && name.starts_with(package))
            })
        })
        .map(|(_, called)| *called)
        .collect()
}

/// Dependencies by line (`egui = ...`), in any table: a workspace names
/// them in `[workspace.dependencies]`.
fn cargo_libraries(text: &str) -> Vec<&'static str> {
    CRATES
        .iter()
        .filter(|(package, _)| {
            text.lines().any(|line| {
                line.split_once(['=', '.'])
                    .is_some_and(|(name, _)| name.trim() == *package)
            })
        })
        .map(|(_, called)| *called)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(root: &Path, path: &str, text: &str) {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    #[test]
    fn a_web_project_names_its_tokens_and_components() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(root, "tailwind.config.ts", "export default {}");
        write(
            root,
            "src/styles/globals.css",
            ":root { --bg: #fff; --fg: #000;\n --ring: red;\n --radius: 4px }",
        );
        write(
            root,
            "src/card.css",
            ".card { --pad: 4px; color: var(--fg) }",
        );
        write(
            root,
            "components.json",
            r#"{"aliases": {"components": "@/components", "ui": "@/components/ui"}}"#,
        );
        write(root, "src/components/ui/button.tsx", "export {}");
        write(
            root,
            "package.json",
            r#"{"dependencies": {"@radix-ui/react-dialog": "1", "react": "19"}}"#,
        );
        assert_eq!(
            describe(root).unwrap(),
            "tokens: tailwind.config.ts, src/styles/globals.css; components: shadcn under \
             src/components/ui, Radix UI"
        );
    }

    #[test]
    fn a_theme_module_counts_by_what_it_holds() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        // Names alone prove nothing: a command palette, a lexer.
        write(root, "src/palette.rs", "pub struct Palette;\n");
        write(root, "src/tokens.rs", "pub enum Token { Plus }\n");
        write(root, "Cargo.toml", "[dependencies]\nserde = \"1\"\n");
        assert_eq!(describe(root), None);
        write(
            root,
            "ui/theme.rs",
            "const A: u32 = 0xF3F0E8;\nconst B: u32 = 0x1C1B19;\nconst C: u32 = 0xB5432A;\n",
        );
        write(root, "ui/Cargo.toml", "[dependencies]\negui = \"0.30\"\n");
        assert_eq!(
            describe(root).unwrap(),
            "tokens: ui/theme.rs; components: egui"
        );
    }

    /// 2.6.0 audit: a monorepo's manifests, read first, once left no
    /// reads for its stylesheet.
    #[test]
    fn many_manifests_do_not_hide_the_tokens() {
        let dir = tempfile::tempdir().unwrap();
        for index in 0..MAX_READS + 5 {
            let path = format!("packages/p{index}/package.json");
            write(dir.path(), &path, "{}");
        }
        write(dir.path(), "web/app.css", "@theme { --a: 1 }");
        assert_eq!(describe(dir.path()).as_deref(), Some("tokens: web/app.css"));
    }

    #[test]
    fn a_broken_or_absent_answer_is_no_answer() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        assert_eq!(describe(root), None);
        write(root, "package.json", "{ not json");
        write(
            root,
            "components.json",
            r#"{"aliases": {"ui": "@/../../etc"}}"#,
        );
        write(root, "bootstrap.min.css", ":root{--a:1;--b:2;--c:3;--d:4}");
        assert_eq!(describe(root), None);
    }
}
