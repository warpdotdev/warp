use chrono::{DateTime, Local};
use warp_ai_agent::review_comments::{
    AttachedReviewComment, AttachedReviewCommentTarget, CommentId, CommentOrigin, LineDiffContent,
};
use warpui::{Entity, ModelContext};

use crate::line::EditorLineLocation;

#[derive(Debug, Clone)]
pub enum PendingCommentEvent {
    NewPendingComment(EditorLineLocation),
    ReopenPendingComment {
        id: CommentId,
        line: EditorLineLocation,
        comment_text: String,
        origin: CommentOrigin,
    },
}

pub enum PendingComment {
    Closed,
    Open { line: EditorLineLocation },
}

pub struct EditorCommentsModel {
    pub pending_comment: PendingComment,
}

impl EditorCommentsModel {
    pub fn new(_ctx: &mut ModelContext<Self>) -> Self {
        Self {
            pending_comment: PendingComment::Closed,
        }
    }
}

impl Entity for EditorCommentsModel {
    type Event = PendingCommentEvent;
}

/// Used solely at the CodeEditorView level, when we don't know
/// the file path, and later converted to a full `AttachedReviewComment`.
#[derive(Clone, Debug)]
pub struct EditorReviewComment {
    pub id: CommentId,
    pub line: EditorLineLocation,
    pub diff_content: LineDiffContent,
    pub comment_content: String,
    pub last_update_time: DateTime<Local>,
}

impl EditorReviewComment {
    pub(crate) fn new(
        line: EditorLineLocation,
        diff_content: LineDiffContent,
        comment_content: String,
    ) -> Self {
        Self {
            id: CommentId::new(),
            line,
            diff_content,
            comment_content,
            last_update_time: Local::now(),
        }
    }

    pub(crate) fn new_with_id(
        id: CommentId,
        line: EditorLineLocation,
        diff_content: LineDiffContent,
        comment_content: String,
    ) -> Self {
        Self {
            id,
            line,
            diff_content,
            comment_content,
            last_update_time: Local::now(),
        }
    }
}

impl TryFrom<AttachedReviewComment> for EditorReviewComment {
    type Error = ();

    fn try_from(comment: AttachedReviewComment) -> Result<Self, Self::Error> {
        match comment.target {
            AttachedReviewCommentTarget::Line { content, line, .. } => Ok(EditorReviewComment {
                id: comment.id,
                line,
                diff_content: content,
                comment_content: comment.content,
                last_update_time: comment.last_update_time,
            }),
            _ => Err(()),
        }
    }
}
#[derive(Debug)]
pub enum CommentEditorEvent {
    ContentChanged,
    CommentSaved {
        id: Option<CommentId>,
        comment_text: String,
        line: Option<EditorLineLocation>,
    },
    CloseEditor,
    DeleteComment {
        id: CommentId,
    },
}
