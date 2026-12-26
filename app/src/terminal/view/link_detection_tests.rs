use std::iter;

use warp_terminal::model::grid::grid_handler::PossiblePath;
use warp_terminal::model::index::Point;
use warp_util::path::CleanPathResult;

use super::super::TerminalView;
use super::{GridHighlightedLink, path_without_trailing_sentence_punctuation};
use crate::terminal::model::terminal_model::WithinModel;

#[test]
fn strips_only_sentence_periods() {
    // A trailing period after a real file name is sentence punctuation.
    assert_eq!(
        path_without_trailing_sentence_punctuation("notes/README.md.").map(|trimmed| trimmed.path),
        Some("notes/README.md")
    );
    assert_eq!(
        path_without_trailing_sentence_punctuation(".gitignore.").map(|trimmed| trimmed.path),
        Some(".gitignore")
    );
    assert_eq!(
        path_without_trailing_sentence_punctuation("C:/Users/c/warp-md-test.md.")
            .map(|trimmed| trimmed.path),
        Some("C:/Users/c/warp-md-test.md")
    );

    // No trailing period -> nothing to trim.
    assert_eq!(
        path_without_trailing_sentence_punctuation("notes/README.md").map(|trimmed| trimmed.path),
        None
    );

    // `.`/`..` path components must be preserved, not treated as punctuation.
    assert_eq!(
        path_without_trailing_sentence_punctuation(".").map(|trimmed| trimmed.path),
        None
    );
    assert_eq!(
        path_without_trailing_sentence_punctuation("..").map(|trimmed| trimmed.path),
        None
    );
    assert_eq!(
        path_without_trailing_sentence_punctuation("foo/.").map(|trimmed| trimmed.path),
        None
    );
    assert_eq!(
        path_without_trailing_sentence_punctuation("foo/..").map(|trimmed| trimmed.path),
        None
    );
    assert_eq!(
        path_without_trailing_sentence_punctuation("foo..").map(|trimmed| trimmed.path),
        None
    );
}

#[test]
fn strips_trailing_fullwidth_sentence_punctuation() {
    let trimmed = path_without_trailing_sentence_punctuation("notes/README.md，")
        .expect("fullwidth comma should be stripped");
    assert_eq!(trimmed.path, "notes/README.md");
    assert_eq!(trimmed.removed_width, 2);

    let trimmed = path_without_trailing_sentence_punctuation("notes/README.md。！？")
        .expect("CJK sentence punctuation should be stripped");
    assert_eq!(trimmed.path, "notes/README.md");
    assert_eq!(trimmed.removed_width, 6);
}

// File paths in mouse-reporting full-screen apps such as Claude Code and Codex
// (https://github.com/warpdotdev/warp/issues/16174, #11157).
mod mouse_reporting_alt_screen {
    use std::path::PathBuf;

    use warp_terminal::model::BlockIndex;
    use warp_terminal::model::grid::grid_handler::Link;
    use warp_terminal::model::index::Point;

    use super::super::{GridHighlightedLink, file_scan_editor_mode, is_modifier_gated_file_link};
    use crate::terminal::GridType;
    use crate::terminal::model::terminal_model::{WithinBlock, WithinModel};
    use crate::terminal::view::TerminalEditor;
    use crate::util::file::FileLink;

    fn alt_screen_point() -> WithinModel<Point> {
        WithinModel::AltScreen(Point::new(0, 0))
    }

    fn link() -> Link {
        Link {
            range: Point::new(0, 0)..=Point::new(0, 4),
            is_empty: false,
        }
    }

    fn file_link() -> FileLink {
        FileLink {
            link: link(),
            absolute_path: PathBuf::from("/tmp/file.rs"),
            line_and_column_num: None,
        }
    }

    #[test]
    fn scans_alt_screen_editor_only_while_modifier_held() {
        assert!(matches!(
            file_scan_editor_mode(TerminalEditor::Yes, &alt_screen_point(), false),
            TerminalEditor::Yes
        ));
        assert!(matches!(
            file_scan_editor_mode(TerminalEditor::Yes, &alt_screen_point(), true),
            TerminalEditor::No
        ));
        assert!(matches!(
            file_scan_editor_mode(TerminalEditor::No, &alt_screen_point(), false),
            TerminalEditor::No
        ));
    }

    #[test]
    fn modifier_does_not_change_block_list_scanning() {
        let position = WithinModel::BlockList(WithinBlock::new(
            Point::new(0, 0),
            BlockIndex::zero(),
            GridType::Output,
        ));
        assert!(matches!(
            file_scan_editor_mode(TerminalEditor::Yes, &position, true),
            TerminalEditor::Yes
        ));
    }

    #[test]
    fn only_alt_screen_file_links_under_mouse_reporting_are_modifier_gated() {
        let alt_file = GridHighlightedLink::File(WithinModel::AltScreen(file_link()));
        let alt_url = GridHighlightedLink::Url(WithinModel::AltScreen(link()));

        assert!(is_modifier_gated_file_link(Some(&alt_file), true));
        // Without mouse reporting (e.g. `less`), paths are detected without the modifier.
        assert!(!is_modifier_gated_file_link(Some(&alt_file), false));
        assert!(!is_modifier_gated_file_link(Some(&alt_url), true));
        assert!(!is_modifier_gated_file_link(None, true));
    }
}

// Regression test for https://github.com/warpdotdev/warp/issues/11477:
// a `.md` path at the end of a sentence captured the trailing period, so the
// resolved file and the highlight range ended in `.md.` and the file failed
// markdown classification. The trailing period must be excluded from both.
#[test]
fn compute_valid_paths_excludes_trailing_sentence_period() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("warp-md-test.md");
    std::fs::write(&file, "# Hello\n").unwrap();

    // The captured token as it would appear in `Drafted at <abs path>.`
    let token = format!("{}.", file.to_string_lossy());
    let end_col = token.chars().count() - 1;
    let candidate = WithinModel::AltScreen(PossiblePath {
        path: CleanPathResult {
            path: token,
            line_and_column_num: None,
        },
        range: Point { row: 0, col: 0 }..=Point {
            row: 0,
            col: end_col,
        },
    });

    let link = TerminalView::compute_valid_paths(
        dir.path().to_str().unwrap(),
        iter::once(candidate),
        1000,
        None,
    )
    .expect("the markdown file should be detected as a link");

    let GridHighlightedLink::File(file_link) = link else {
        panic!("expected a file link");
    };
    let file_link = file_link.get_inner();

    // The resolved file excludes the trailing period (so it classifies as `.md`)...
    assert_eq!(
        file_link.absolute_path.file_name().unwrap(),
        "warp-md-test.md"
    );
    // ...and the highlighted range stops before the trailing period.
    assert_eq!(
        *file_link.link.range().end(),
        Point {
            row: 0,
            col: end_col - 1,
        }
    );
}

#[test]
fn compute_valid_paths_excludes_trailing_fullwidth_sentence_punctuation() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("warp-md-test.md");
    std::fs::write(&file, "# Hello\n").unwrap();

    let token = format!("{}，", file.to_string_lossy());
    let punctuation_width = 2;
    let end_col = token.chars().count();
    let candidate = WithinModel::AltScreen(PossiblePath {
        path: CleanPathResult {
            path: token,
            line_and_column_num: None,
        },
        range: Point { row: 0, col: 0 }..=Point {
            row: 0,
            col: end_col,
        },
    });

    let link = TerminalView::compute_valid_paths(
        dir.path().to_str().unwrap(),
        iter::once(candidate),
        1000,
        None,
    )
    .expect("the markdown file should be detected as a link");

    let GridHighlightedLink::File(file_link) = link else {
        panic!("expected a file link");
    };
    let file_link = file_link.get_inner();

    assert_eq!(
        file_link.absolute_path.file_name().unwrap(),
        "warp-md-test.md"
    );
    assert_eq!(
        *file_link.link.range().end(),
        Point {
            row: 0,
            col: end_col - punctuation_width,
        }
    );
}

#[test]
fn compute_valid_paths_keeps_trailing_fullwidth_punctuation_when_it_is_the_filename() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("warp-md-test.md，");
    std::fs::write(&file, "# Hello\n").unwrap();

    let token = file.to_string_lossy().to_string();
    let end_col = token.chars().count();
    let candidate = WithinModel::AltScreen(PossiblePath {
        path: CleanPathResult {
            path: token,
            line_and_column_num: None,
        },
        range: Point { row: 0, col: 0 }..=Point {
            row: 0,
            col: end_col,
        },
    });

    let link = TerminalView::compute_valid_paths(
        dir.path().to_str().unwrap(),
        iter::once(candidate),
        1000,
        None,
    )
    .expect("the file with fullwidth punctuation should be detected as a link");

    let GridHighlightedLink::File(file_link) = link else {
        panic!("expected a file link");
    };
    let file_link = file_link.get_inner();

    assert_eq!(
        file_link.absolute_path.file_name().unwrap(),
        "warp-md-test.md，"
    );
    assert_eq!(
        *file_link.link.range().end(),
        Point {
            row: 0,
            col: end_col,
        }
    );
}
