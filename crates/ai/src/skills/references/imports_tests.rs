use super::*;

fn entry_values(entries: &[ImportedSkillEntry]) -> Vec<(&str, &str)> {
    entries
        .iter()
        .map(|entry| (entry.entry.value(), entry.authored.as_str()))
        .collect()
}

#[test]
fn import_selectors_resolve_inside_the_shared_source_folder() {
    let import = parse_shared_import_file(
        "source: warpdotdev/factory-dev\n\
         path: ./shared[1]//components/\n\
         bundles: [engineering, missing]\n\
         runners:\n  include: [standard]\n\
         skills:\n  include: [extra, \"qa-*\", docs/guide, \"tools/*\"]\n  exclude: [\"legacy*\"]\n",
    )
    .unwrap();
    assert_eq!(
        (import.source.owner.as_str(), import.source.repo.as_str()),
        ("warpdotdev", "factory-dev")
    );
    assert_eq!(import.path, "shared[1]/components");
    let bundles = parse_shared_exports_skill_bundles(
        "schemaVersion: v1alpha2\n\
         bundles:\n  engineering:\n    workers: [coordinator]\n    skills: [revision-push-guard]\n  \
         runners-only:\n    runners: [standard]\n",
    )
    .unwrap();
    assert_eq!(bundles["runners-only"], []);

    let selection = import.select(&bundles);
    assert_eq!(
        entry_values(&selection.include),
        [
            (
                "shared[1]/components/skills/revision-push-guard",
                "revision-push-guard"
            ),
            ("shared[1]/components/skills/extra", "extra"),
            ("shared[[]1]/components/skills/qa-*", "qa-*"),
            ("shared[1]/components/docs/guide", "docs/guide"),
            ("shared[[]1]/components/tools/*", "tools/*"),
        ]
    );
    assert!(matches!(
        selection.include[2].entry,
        SkillReferenceEntry::PathGlob(_)
    ));
    assert_eq!(
        entry_values(&selection.exclude),
        [("shared[[]1]/components/skills/legacy*", "legacy*")]
    );
    assert_eq!(selection.missing_bundles, ["missing"]);
}

#[test]
fn import_paths_cannot_leave_the_repository() {
    for (path, error) in [
        ("../outside", SkillReferenceParseError::ParentPath),
        ("a/../../b", SkillReferenceParseError::ParentPath),
        ("/abs", SkillReferenceParseError::AbsolutePath),
        ("c:\\\\x", SkillReferenceParseError::MalformedSource),
    ] {
        let contents = format!("source: acme/shared\npath: \"{path}\"\nbundles: [a]\n");
        assert_eq!(parse_shared_import_file(&contents), Err(error), "{path}");
    }
}
