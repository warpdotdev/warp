use std::borrow::Cow;
use std::cmp::Ordering;
use std::ops::Range;

use itertools::Itertools;
use warp_util::path::ShellFamily;
use warpui::clipboard::ClipboardContent;
use warpui::keymap::Keystroke;
use warpui::platform::OperatingSystem;

/// Max image size is 3.75 MB (5 MB after ~33% Base64 inflation).
pub const MAX_IMAGE_SIZE_BYTES: usize = 3750 * 1000;

/// Maximum number of images that can be attached per query/task.
pub const MAX_IMAGE_COUNT_FOR_QUERY: usize = 20;

pub trait SliceExt<T: 'static> {
    fn find_insertion_index<'a, F, E>(&'a self, compare: F) -> Result<usize, E>
    where
        F: FnMut(&'a T) -> Result<Ordering, E>;
}

impl<T: 'static> SliceExt<T> for [T] {
    fn find_insertion_index<'a, F, E>(&'a self, mut f: F) -> Result<usize, E>
    where
        F: FnMut(&'a T) -> Result<Ordering, E>,
    {
        use Ordering::*;

        let mut size = self.len();
        if size == 0 {
            return Ok(0);
        }
        let mut base = 0usize;
        while size > 1 {
            let half = size / 2;
            let mid = base + half;
            let cmp = f(unsafe { self.get_unchecked(mid) })?;
            base = if cmp == Greater { base } else { mid };
            size -= half;
        }
        let cmp = f(unsafe { self.get_unchecked(base) })?;
        if cmp == Equal {
            Ok(base)
        } else {
            Ok(base + (cmp == Less) as usize)
        }
    }
}

pub fn merge_ranges(mut ranges: Vec<Range<usize>>) -> Vec<Range<usize>> {
    let mut i = 1;
    while i < ranges.len() {
        if ranges[i - 1].end.cmp(&ranges[i].start) >= Ordering::Equal {
            let removed = ranges.remove(i);
            if removed.start.cmp(&ranges[i - 1].start) < Ordering::Equal {
                ranges[i - 1].start = removed.start;
            }
            if removed.end.cmp(&ranges[i - 1].end) > Ordering::Equal {
                ranges[i - 1].end = removed.end;
            }
        } else {
            i += 1;
        }
    }
    ranges
}

pub fn clipboard_content_with_escaped_paths(
    mut content: ClipboardContent,
    shell_family: Option<ShellFamily>,
    replace_newlines_with_spaces: bool,
) -> String {
    if replace_newlines_with_spaces {
        content = ClipboardContent {
            plain_text: content.plain_text.replace('\n', " "),
            ..content
        }
    }
    match content.paths {
        Some(paths) => paths
            .iter()
            .map(|path| match shell_family {
                Some(shell_family) => shell_family.escape(path),
                None => Cow::Borrowed(path.as_ref()),
            })
            .join(" "),
        None => content.plain_text,
    }
}

pub fn cmd_or_ctrl_shift(key: &str) -> String {
    if OperatingSystem::get().is_mac() {
        format!("cmd-{key}")
    } else {
        let key = if Keystroke::is_valid_special_key(key) {
            Cow::Borrowed(key)
        } else {
            if cfg!(debug_assertions) {
                let stroke = key.chars().next().expect("Character should exist");

                if !stroke.is_ascii_lowercase() {
                    panic!(
                        "Tried to register a ctrl-shift-{key} shortcut which is invalid because the {key} character needs to be modified by the shift character."
                    );
                }
            }
            key.to_ascii_uppercase().into()
        };
        format!("ctrl-shift-{key}")
    }
}
