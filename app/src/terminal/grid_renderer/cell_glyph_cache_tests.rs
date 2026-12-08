use super::*;

#[test]
fn text_presentation_base_accepts_a_character_followed_by_vs15() {
    assert_eq!(text_presentation_base("\u{23F8}\u{FE0E}"), Some('\u{23F8}'));
    assert_eq!(text_presentation_base("\u{2764}\u{FE0E}"), Some('\u{2764}'));
}

#[test]
fn text_presentation_base_rejects_other_cell_contents() {
    // A bare character, emoji presentation (VS16), and combining sequences keep
    // going through text layout.
    assert_eq!(text_presentation_base(""), None);
    assert_eq!(text_presentation_base("\u{23F8}"), None);
    assert_eq!(text_presentation_base("\u{23F8}\u{FE0F}"), None);
    assert_eq!(text_presentation_base("\u{FE0E}"), None);
    assert_eq!(text_presentation_base("e\u{301}"), None);
    assert_eq!(text_presentation_base("\u{23F8}\u{FE0E}\u{301}"), None);
}
