use std::time::Duration;

use super::format_ass_timecode;

pub(crate) const DURATION: Duration = Duration::from_secs(2);

// Artwork source: warp-server/client/packages/factory/src/components/foundations/warp/
// warp-wordmark.tsx (WarpWordmark). SVG coordinates are scaled by 64 and rounded for ASS \p7 units.
const WORDMARK: &str = include_str!("../assets/warp-wordmark.ass");

pub(crate) fn append(script: &mut String, dimensions: (u32, u32), start: Duration) {
    let (width, height) = dimensions;
    let end = format_ass_timecode(start + DURATION);
    let start = format_ass_timecode(start);
    let x = width / 2;
    let y = height / 2;
    let logo_scale = (f64::from(width) * 0.22).min(f64::from(height) * 0.55) / 94.6551 * 100.0;
    let wordmark = WORDMARK.trim_end();
    script.push_str(&format!(
        "Dialogue: 10,{start},{end},Cursor,,0,0,0,,\
         {{\\an7\\pos(0,0)\\bord0\\shad0\\1c&HFF1E2A&\\fad(1000,0)\\p1}}\
         m 0 0 l {width} 0 {width} {height} 0 {height} c\n\
         Dialogue: 11,{start},{end},Cursor,,0,0,0,,\
         {{\\an5\\pos({x},{y})\\bord0\\shad0\\1c&HFFFFFF&\\fad(1000,0)\
         \\fscx{logo_scale:.3}\\fscy{logo_scale:.3}\\p7}}{wordmark}\n"
    ));
}
