//! Parser for the skill selections of Factory import files (`imports/<name>.yaml`) and of the
//! bundles in a shared source's exports manifest. Only the fields that select skills are read; the
//! server validates the rest of both files.

use std::collections::HashMap;

use yaml_rust::{Yaml, YamlLoader};

use super::{
    SkillReferenceEntry, SkillReferenceFile, SkillReferenceParseError, SkillSource,
    check_yaml_structure, parse_entries, parse_source,
};

/// The root file of a shared source, in the import's `path` folder.
pub const SHARED_SOURCE_EXPORTS_FILE: &str = "warp-factory-object-exports.yaml";

const SKILLS_KIND: &str = "skills";

/// The skill selections of one import file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SharedImportFile {
    pub source: SkillSource,
    /// The shared source's folder relative to the repository root, without leading, trailing or
    /// repeated `/` and `.` segments; empty for the root.
    pub path: String,
    pub bundles: Vec<String>,
    pub include: Vec<SkillReferenceEntry>,
    /// Removes skills selected by `include` and by the bundles.
    pub exclude: Vec<SkillReferenceEntry>,
}

/// One skill selector of an import, in repository terms.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportedSkillEntry {
    pub entry: SkillReferenceEntry,
    /// The selector as the import file or bundle wrote it.
    pub authored: String,
}

/// An import's skill selectors resolved against its shared source's bundles.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportedSkillSelection {
    pub include: Vec<ImportedSkillEntry>,
    pub exclude: Vec<ImportedSkillEntry>,
    /// Bundles the import names that the exports manifest doesn't declare.
    pub missing_bundles: Vec<String>,
}

impl ImportedSkillSelection {
    /// The reference that loads the selected skills from a checkout of `source`.
    pub fn reference(&self, source: &SkillSource) -> SkillReferenceFile {
        let entries = |entries: &[ImportedSkillEntry]| {
            entries.iter().map(|entry| entry.entry.clone()).collect()
        };
        SkillReferenceFile {
            source: source.clone(),
            include: entries(&self.include),
            exclude: entries(&self.exclude),
        }
    }
}

impl SharedImportFile {
    /// Whether the import can select skills, which it does through `include` or through any bundle.
    pub fn may_select_skills(&self) -> bool {
        !self.include.is_empty() || !self.bundles.is_empty()
    }

    /// Resolves the import's selectors against `bundles`, the skill selectors of each bundle in
    /// the source's exports manifest. A name selects a folder directly in the source's `skills`
    /// folder by folder name, and a path is relative to the source's folder.
    pub fn select(
        &self,
        bundles: &HashMap<String, Vec<SkillReferenceEntry>>,
    ) -> ImportedSkillSelection {
        let mut include = Vec::new();
        let mut missing_bundles = Vec::new();
        for bundle in &self.bundles {
            match bundles.get(bundle) {
                Some(entries) => include.extend(entries.iter().map(|entry| self.imported(entry))),
                None => missing_bundles.push(bundle.clone()),
            }
        }
        include.extend(self.include.iter().map(|entry| self.imported(entry)));
        ImportedSkillSelection {
            include,
            exclude: self
                .exclude
                .iter()
                .map(|entry| self.imported(entry))
                .collect(),
            missing_bundles,
        }
    }

    fn imported(&self, authored: &SkillReferenceEntry) -> ImportedSkillEntry {
        let literal_prefix = escape_glob(&self.path);
        let join = |prefix: &str, relative: &str| match prefix {
            "" => relative.to_owned(),
            prefix => format!("{prefix}/{relative}"),
        };
        let entry = match authored {
            SkillReferenceEntry::Name(name) => {
                SkillReferenceEntry::Path(join(&self.path, &format!("{SKILLS_KIND}/{name}")))
            }
            SkillReferenceEntry::NameGlob(glob) => SkillReferenceEntry::PathGlob(join(
                &literal_prefix,
                &format!("{SKILLS_KIND}/{glob}"),
            )),
            SkillReferenceEntry::Path(path) => SkillReferenceEntry::Path(join(&self.path, path)),
            SkillReferenceEntry::PathGlob(glob) => {
                SkillReferenceEntry::PathGlob(join(&literal_prefix, glob))
            }
        };
        ImportedSkillEntry {
            entry,
            authored: authored.value().to_owned(),
        }
    }
}

/// Wraps the glob syntax characters of a literal path in one-character classes.
fn escape_glob(path: &str) -> String {
    path.chars()
        .map(|character| match character {
            '*' | '?' | '[' => format!("[{character}]"),
            character => character.to_string(),
        })
        .collect()
}

/// Parses the contents of one import file.
pub fn parse_shared_import_file(
    contents: &str,
) -> Result<SharedImportFile, SkillReferenceParseError> {
    let mapping = load_mapping(contents)?;
    let field = |key: &str| mapping.get(&Yaml::String(key.to_owned()));
    let source = parse_source(field("source"))?;
    let path = match field("path") {
        None | Some(Yaml::Null) => String::new(),
        Some(Yaml::String(path)) => normalized_source_path(path)?,
        Some(_) => return Err(SkillReferenceParseError::NonStringEntry),
    };
    let bundles = match field("bundles") {
        None | Some(Yaml::Null) => Vec::new(),
        Some(Yaml::Array(names)) => names
            .iter()
            .map(|name| match name {
                Yaml::String(name) if !name.trim().is_empty() => Ok(name.trim().to_owned()),
                _ => Err(SkillReferenceParseError::NonStringEntry),
            })
            .collect::<Result<_, _>>()?,
        Some(_) => return Err(SkillReferenceParseError::NonStringEntry),
    };
    let (include, exclude) = match field(SKILLS_KIND) {
        None | Some(Yaml::Null) => (Vec::new(), Vec::new()),
        Some(Yaml::Hash(selection)) => {
            let entries = |key: &str| match selection.get(&Yaml::String(key.to_owned())) {
                None | Some(Yaml::Null) => Ok(Vec::new()),
                Some(value) => parse_entries(value),
            };
            (entries("include")?, entries("exclude")?)
        }
        Some(_) => return Err(SkillReferenceParseError::InvalidYaml),
    };
    Ok(SharedImportFile {
        source,
        path,
        bundles,
        include,
        exclude,
    })
}

/// Parses an exports manifest into each bundle's skill selectors. A bundle that selects no skills
/// maps to an empty list.
pub fn parse_shared_exports_skill_bundles(
    contents: &str,
) -> Result<HashMap<String, Vec<SkillReferenceEntry>>, SkillReferenceParseError> {
    let mapping = load_mapping(contents)?;
    let bundles = match mapping.get(&Yaml::String("bundles".to_owned())) {
        None | Some(Yaml::Null) => return Ok(HashMap::new()),
        Some(Yaml::Hash(bundles)) => bundles,
        Some(_) => return Err(SkillReferenceParseError::InvalidYaml),
    };
    bundles
        .iter()
        .map(|(name, kinds)| {
            let Yaml::String(name) = name else {
                return Err(SkillReferenceParseError::InvalidYaml);
            };
            let skills = match kinds {
                Yaml::Null => None,
                Yaml::Hash(kinds) => kinds.get(&Yaml::String(SKILLS_KIND.to_owned())),
                _ => return Err(SkillReferenceParseError::InvalidYaml),
            };
            let entries = match skills {
                None | Some(Yaml::Null) => Vec::new(),
                Some(value) => parse_entries(value)?,
            };
            Ok((name.clone(), entries))
        })
        .collect()
}

fn load_mapping(contents: &str) -> Result<yaml_rust::yaml::Hash, SkillReferenceParseError> {
    check_yaml_structure(contents)?;
    let documents =
        YamlLoader::load_from_str(contents).map_err(|_| SkillReferenceParseError::InvalidYaml)?;
    match documents.as_slice() {
        [] => Err(SkillReferenceParseError::MissingSource),
        [Yaml::Hash(mapping)] => Ok(mapping.clone()),
        [root] if root.is_null() => Err(SkillReferenceParseError::MissingSource),
        _ => Err(SkillReferenceParseError::InvalidYaml),
    }
}

/// Rejects the paths the server rejects for an import's `path`, so a checkout's files outside the
/// shared source are never selected.
fn normalized_source_path(path: &str) -> Result<String, SkillReferenceParseError> {
    let path = path.trim();
    if path.starts_with('/') {
        return Err(SkillReferenceParseError::AbsolutePath);
    }
    if path.contains(['\\', ':', '\0']) {
        return Err(SkillReferenceParseError::MalformedSource);
    }
    let segments = path
        .split('/')
        .filter(|segment| !segment.is_empty() && *segment != ".")
        .collect::<Vec<_>>();
    if segments.contains(&"..") {
        return Err(SkillReferenceParseError::ParentPath);
    }
    Ok(segments.join("/"))
}

#[cfg(test)]
#[path = "imports_tests.rs"]
mod tests;
