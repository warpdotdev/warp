pub use warp_ai_agent::review_comments::{
    AttachedReviewComment, AttachedReviewCommentTarget, CommentId, CommentOrigin,
    ImportedCommentDetails, LineDiffContent,
};
use warp_util::local_or_remote_path::LocalOrRemotePath;

use crate::ai::agent::{CurrentHead, DiffBase};
use crate::code::editor::EditorReviewComment;

pub(crate) fn attached_review_comment_from_editor(
    comment: EditorReviewComment,
    absolute_file_path: LocalOrRemotePath,
    base: Option<DiffBase>,
    head: Option<CurrentHead>,
) -> AttachedReviewComment {
    AttachedReviewComment {
        id: comment.id,
        content: comment.comment_content,
        base,
        head,
        target: AttachedReviewCommentTarget::Line {
            absolute_file_path,
            line: comment.line,
            content: comment.diff_content,
        },
        last_update_time: comment.last_update_time,
        outdated: false,
        origin: CommentOrigin::Native,
    }
}

#[cfg(test)]
#[path = "comment_tests.rs"]
mod tests;
