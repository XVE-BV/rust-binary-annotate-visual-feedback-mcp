//! Skills served over MCP (SEP-2640, `io.modelcontextprotocol/skills`).
//!
//! The `skills/<name>/SKILL.md` files at the repo root are compiled into the
//! binary, so there is no path to find at runtime and a skill always matches
//! the tools of the binary that serves it. `main.rs` wires `skills/list`,
//! `skills/get`, `resources/list` and `resources/read` to this module.
//!
//! Hosts compare the entry from `skills/list` with the file's own frontmatter
//! and refuse a mismatch, so the frontmatter is read from the embedded bytes
//! and kept to exactly two lines: `name` and `description`.

use std::sync::OnceLock;

use rmcp::model::{Resource, Skill, SkillFrontmatter, SkillResource, SkillResources};

/// Directory under `skills/` and the exact text of its SKILL.md. Adding a
/// skill is one directory plus one row; a test fails when the two disagree.
const EMBEDDED: [(&str, &str); 2] = [
    (
        "feedback-loop-skill",
        include_str!("../skills/feedback-loop-skill/SKILL.md"),
    ),
    (
        "source-hints-skill",
        include_str!("../skills/source-hints-skill/SKILL.md"),
    ),
];

struct Entry {
    skill: Skill,
    text: &'static str,
}

fn uri(name: &str) -> String {
    format!("skill://{name}/SKILL.md")
}

/// `name` and `description` from a SKILL.md that starts with exactly
/// `---`, `name: …`, `description: …`, `---`.
fn frontmatter(text: &str) -> Option<(&str, &str)> {
    let mut lines = text.lines();
    let opens = lines.next()? == "---";
    let name = lines.next()?.strip_prefix("name: ")?;
    let description = lines.next()?.strip_prefix("description: ")?;
    (opens && lines.next()? == "---").then_some((name, description))
}

fn catalog() -> &'static [Entry] {
    static CATALOG: OnceLock<Vec<Entry>> = OnceLock::new();
    CATALOG.get_or_init(|| {
        EMBEDDED
            .iter()
            .map(|&(dir, text)| {
                // The tests load the catalog, so a malformed file never ships.
                let (name, description) = frontmatter(text)
                    .unwrap_or_else(|| panic!("skills/{dir}/SKILL.md: bad frontmatter"));
                let uri = uri(dir);
                let files = vec![SkillResource::from_bytes(uri.clone(), text.as_bytes())];
                Entry {
                    skill: Skill::new(
                        uri,
                        SkillFrontmatter::new(name, description),
                        SkillResources::Files(files),
                    ),
                    text,
                }
            })
            .collect()
    })
}

/// `skills/list`.
pub fn list() -> Vec<Skill> {
    catalog().iter().map(|e| e.skill.clone()).collect()
}

/// `skills/get`, by the URI of the skill's SKILL.md.
pub fn get(uri: &str) -> Option<Skill> {
    catalog()
        .iter()
        .find(|e| e.skill.uri == uri)
        .map(|e| e.skill.clone())
}

/// `resources/list`: each skill's SKILL.md.
pub fn resources() -> Vec<Resource> {
    catalog()
        .iter()
        .map(|e| {
            Resource::new(e.skill.uri.clone(), e.skill.frontmatter.name.clone())
                .with_description(e.skill.frontmatter.description.clone())
                .with_mime_type("text/markdown")
        })
        .collect()
}

/// `resources/read`: the exact embedded text the digest in `skills/list` describes.
pub fn read(uri: &str) -> Option<&'static str> {
    catalog()
        .iter()
        .find(|e| e.skill.uri == uri)
        .map(|e| e.text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_skill_directory_is_served_under_its_own_name() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("skills");
        let mut on_disk: Vec<String> = std::fs::read_dir(root)
            .expect("skills/ exists")
            .flatten()
            .filter(|d| d.path().join("SKILL.md").is_file())
            .map(|d| d.file_name().to_string_lossy().into_owned())
            .collect();
        on_disk.sort();
        let mut served: Vec<&str> = EMBEDDED.iter().map(|&(dir, _)| dir).collect();
        served.sort_unstable();
        assert_eq!(on_disk, served, "skills/ directories and EMBEDDED differ");
        for (entry, (dir, _)) in catalog().iter().zip(EMBEDDED) {
            assert_eq!(entry.skill.frontmatter.name, dir, "name is the directory");
            assert_eq!(entry.skill.uri, format!("skill://{dir}/SKILL.md"));
            entry.skill.validate().expect("a valid SEP-2640 entry");
        }
    }

    /// Claude Code drops the descriptions of the least used skills first once
    /// its listing budget is full; short ones survive. One line, and no ": ",
    /// so every YAML parser reads the value the way `frontmatter` does.
    #[test]
    fn descriptions_are_short_plain_one_liners() {
        for entry in catalog() {
            let (name, d) = (
                &entry.skill.frontmatter.name,
                &entry.skill.frontmatter.description,
            );
            let n = d.chars().count();
            assert!(n <= 250, "{name}: description is {n} chars, max 250");
            assert!(
                !d.contains(": ") && !d.contains(" #"),
                "{name}: not plain YAML"
            );
            assert!(
                d.starts_with(|c: char| c.is_ascii_alphanumeric()),
                "{name}: starts with a YAML indicator"
            );
        }
    }

    #[test]
    fn reading_a_skill_returns_the_bytes_its_digest_describes() {
        for skill in list() {
            let text = read(&skill.uri).expect("listed skills are readable");
            let SkillResources::Files(files) = &skill.resources else {
                panic!("skills list their files");
            };
            assert_eq!(files.len(), 1);
            files[0]
                .verify(text.as_bytes())
                .expect("digest and size match");
            assert_eq!(get(&skill.uri), Some(skill));
        }
        assert_eq!(resources().len(), EMBEDDED.len());
        assert!(read("skill://nope/SKILL.md").is_none() && get("skill://nope/SKILL.md").is_none());
    }

    #[test]
    fn frontmatter_must_be_exactly_name_and_description() {
        assert_eq!(
            frontmatter("---\nname: a\ndescription: b c\n---\nbody"),
            Some(("a", "b c"))
        );
        assert_eq!(frontmatter("name: a\ndescription: b\n---\n"), None);
        assert_eq!(
            frontmatter("---\nname: a\nlicense: MIT\ndescription: b\n---\n"),
            None
        );
        assert_eq!(frontmatter("---\nname: a\ndescription: b\n"), None);
    }
}
