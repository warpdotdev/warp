use std::time::Duration;

use super::format_ass_timecode;

pub(crate) const DURATION: Duration = Duration::from_secs(2);

// Normalize the SVG's margins; ASS otherwise includes them in drawing alignment.
// Coordinates retain 1/64-pixel precision to preserve the glyph's small Bézier details.
const LOGO: &str = concat!(
    "m 601 1 b 600 1 600 2 600 4 l 411 783 ",
    "b 411 785 411 786 411 787 b 411 787 412 788 412 788 ",
    "b 413 789 414 789 416 789 l 1044 789 b 1115 789 1174 729 1174 655 ",
    "l 1174 134 b 1174 60 1115 0 1044 0 l 605 0 ",
    "b 603 0 603 0 602 0 b 602 0 601 1 601 1 c ",
    "m 485 151 b 485 152 485 153 484 155 l 316 859 ",
    "b 315 861 315 862 315 863 b 315 863 316 864 316 864 ",
    "b 317 865 318 865 321 865 l 579 865 b 581 865 583 865 583 865 ",
    "b 584 866 584 866 585 867 b 585 868 585 869 584 871 l 569 934 ",
    "b 569 936 569 937 568 937 b 568 937 567 938 567 938 ",
    "b 566 938 566 938 564 938 l 129 938 b 58 938 0 878 0 804 ",
    "l 0 283 b 0 209 58 149 129 149 l 479 149 ",
    "b 482 149 483 149 483 150 b 484 150 485 151 485 151 c"
);

pub(crate) fn append(script: &mut String, dimensions: (u32, u32), start: Duration) {
    let (width, height) = dimensions;
    let end = format_ass_timecode(start + DURATION);
    let start = format_ass_timecode(start);
    let x = width / 2;
    let y = height / 2;
    let logo_scale = f64::from(width.min(height)) * 0.18 / 20.0 * 100.0;
    script.push_str(&format!(
        "Dialogue: 10,{start},{end},Cursor,,0,0,0,,\
         {{\\an7\\pos(0,0)\\bord0\\shad0\\1c&HFF1E2A&\\fad(500,0)\\p1}}\
         m 0 0 l {width} 0 {width} {height} 0 {height} c\n\
         Dialogue: 11,{start},{end},Cursor,,0,0,0,,\
         {{\\an5\\pos({x},{y})\\bord0\\shad0\\1c&HFFFFFF&\\fad(500,500)\
         \\fscx{logo_scale:.3}\\fscy{logo_scale:.3}\\p7}}{LOGO}\n"
    ));
}
