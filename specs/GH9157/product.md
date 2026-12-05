# Copy removed text in unified Code Review

[Issue #9157](https://github.com/warpdotdev/warp/issues/9157)

## Summary

Reviewers can read removed lines in a unified diff, but cannot select their text to copy it. Let reviewers drag over part of a removed line or several consecutive removed lines and copy the selection with the usual Copy shortcut.

## Behavior

1. In unified Code Review, dragging from within a removed row selects text at the same character precision as ordinary editor text. This works in a deletion-only hunk, on the removed side of a replacement, and in a fully deleted text file. A drag can start at either end of the range. The editor highlights the selected characters and keeps the removed-row indicator visible.
2. With the diff focused, the configured Copy shortcut puts the selected original text on the clipboard as plain text in reading order. Include selected indentation, whitespace, and line breaks between selected rows, using the editor's usual clipboard line endings. Exclude line numbers, diff markers, and visual wrap breaks. Selecting through the end of the last row's text does not append a newline.
3. A drag that starts on removed text stays within that consecutive run of removed rows. Dragging above or below the run within the same file's text stops the selection at the run's boundary. Releasing outside that file's text area cancels the drag. A drag that starts on added or unchanged text continues to select and copy working-file text, skipping interleaved removed rows.
4. A removed-text selection has no insertion caret. Typing, Paste, Cut, Backspace, and Delete with that selection active leave the file and clipboard intact. Clicking added or unchanged text, using a cursor-movement command, or invoking Select All clears the removed selection and acts on the working file where applicable. Clicking a removed row without selecting text gives focus to the diff, and Copy with an empty removed-text selection leaves the clipboard intact.
5. Escape, leaving the diff, and replacing the file's diff clear its removed-text selection. Scrolling or wrapping the same diff preserves the selection. If Copy reaches an expired removed selection, the clipboard keeps its contents. If the selection is cleared during a drag, releasing the pointer does not create a selection in the working file.

This proposal covers pointer selection and the existing keyboard Copy command in unified Code Review. Split-view selection is covered by [#7043](https://github.com/warpdotdev/warp/issues/7043).
