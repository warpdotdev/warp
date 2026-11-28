use std::time::Duration;

use super::format_ass_timecode;

pub(crate) const DURATION: Duration = Duration::from_secs(2);

// Outlining the media player's WarpWordmark keeps its lettering independent of installed fonts.
const LOGO: &str = concat!(
    "m 911 0 l 1582 0 b 1691 0 1779 91 1779 203 l 1776 1005 b 1776 1118 1688 1209 1580 1209 ",
    "l 619 1209 l 911 0 c m 736 195 l 195 195 b 87 195 0 286 0 398 l 0 1203 b 0 1315 88 ",
    "1413 196 1413 l 861 1413 l 888 1302 l 476 1302 l 736 195 c m 5384 398 l 5384 516 b ",
    "5436 434 5543 378 5653 378 b 5879 378 6058 565 6058 804 b 6058 1043 5879 1230 5653 ",
    "1230 b 5543 1230 5436 1173 5384 1092 l 5384 1633 l 5187 1633 l 5187 398 l 5384 398 c m ",
    "5862 804 b 5862 660 5757 551 5618 551 b 5481 551 5376 660 5376 804 b 5376 948 5481 ",
    "1056 5618 1056 b 5757 1056 5862 948 5862 804 c m 5072 399 l 5072 600 b 5040 583 5007 ",
    "576 4968 576 b 4850 576 4768 663 4768 796 l 4768 1210 l 4570 1210 l 4570 398 l 4768 ",
    "398 l 4768 525 b 4808 444 4890 383 4992 383 b 5030 383 5052 389 5072 399 c m 4167 398 ",
    "l 4365 398 l 4365 1210 l 4167 1210 l 4167 1092 b 4117 1173 4010 1230 3900 1230 b 3674 ",
    "1230 3495 1043 3495 804 b 3495 565 3674 378 3900 378 b 4010 378 4117 434 4167 516 l ",
    "4167 398 c m 3691 804 b 3691 948 3796 1056 3933 1056 b 4072 1056 4178 948 4178 804 b ",
    "4178 660 4072 551 3933 551 b 3796 551 3691 660 3691 804 c m 3491 398 l 3078 1257 l ",
    "2842 740 l 2604 1257 l 2193 398 l 2402 398 l 2620 881 l 2847 367 l 3074 881 l 3288 398 ",
    "l 3491 398 c",
);

pub(crate) fn append(script: &mut String, dimensions: (u32, u32), start: Duration) {
    let (width, height) = dimensions;
    let end = format_ass_timecode(start + DURATION);
    let start = format_ass_timecode(start);
    let x = width / 2;
    let y = height / 2;
    let logo_scale = (f64::from(width) * 0.22).min(f64::from(height) * 0.55) / 94.6551 * 100.0;
    script.push_str(&format!(
        "Dialogue: 10,{start},{end},Cursor,,0,0,0,,\
         {{\\an7\\pos(0,0)\\bord0\\shad0\\1c&HFF1E2A&\\fad(1000,0)\\p1}}\
         m 0 0 l {width} 0 {width} {height} 0 {height} c\n\
         Dialogue: 11,{start},{end},Cursor,,0,0,0,,\
         {{\\an5\\pos({x},{y})\\bord0\\shad0\\1c&HFFFFFF&\\fad(1000,0)\
         \\fscx{logo_scale:.3}\\fscy{logo_scale:.3}\\p7}}{LOGO}\n"
    ));
}
