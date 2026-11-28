use std::time::Duration;

use super::format_ass_timecode;

pub(crate) const DURATION: Duration = Duration::from_secs(2);

// Normalize the bundled warp-logo-with-light-title.svg margins for ASS drawing alignment.
// Outlined lettering keeps the wordmark independent of installed fonts.
const LOGO: &str = concat!(
    "m 4981 0 l 8654 0 b 9249 0 9731 498 9731 1113 l 9731 5432 b 9731 6046 9249 6544 8654 ",
    "6544 l 3397 6544 l 4981 0 c m 4027 1240 l 1068 1240 b 478 1240 0 1738 0 2352 l 0 6672 b ",
    "0 7286 478 7784 1068 7784 l 4710 7784 l 4856 7176 l 2603 7176 l 4027 1240 c m 14142 6542 ",
    "l 12522 1242 l 13437 1242 l 14583 5290 l 15824 1242 l 16687 1242 l 17928 5290 l 19063 ",
    "1242 l 19999 1242 l 18369 6542 l 17496 6542 l 16256 2514 l 15015 6542 l 14142 6542 c m ",
    "24034 3093 b 24034 2367 23518 1904 22740 1904 b 22015 1904 21499 2335 21426 3051 l 20595 ",
    "2893 b 20753 1841 21625 1158 22740 1158 b 24023 1158 24917 1915 24917 3145 l 24917 6542 ",
    "l 24034 6542 l 24034 5637 b 23729 6247 23035 6626 22267 6626 b 21205 6626 20479 5974 ",
    "20479 5059 b 20479 4039 21310 3482 23003 3313 l 24034 3198 l 24034 3093 c m 21373 5049 b ",
    "21373 5543 21794 5890 22404 5890 b 23434 5890 24034 5206 24034 4144 l 24034 3892 l 23003 ",
    "4008 b 21930 4123 21373 4491 21373 5049 c m 30934 3040 l 30040 3208 b 29998 2420 29504 ",
    "1967 28705 1967 b 27727 1967 27096 2851 27096 4270 l 27096 6542 l 26202 6542 l 26202 ",
    "1242 l 27096 1242 l 27096 2283 b 27485 1526 28137 1158 28915 1158 b 30093 1158 30892 ",
    "1894 30934 3040 c m 31887 8456 l 31887 1242 l 32781 1242 l 32781 2009 b 33065 1526 33759 ",
    "1158 34527 1158 b 36157 1158 37061 2335 37061 3892 b 37061 5448 36136 6626 34506 6626 b ",
    "33833 6626 33139 6290 32781 5806 l 32781 8456 l 31887 8456 c m 34421 5827 b 35473 5827 ",
    "36157 5059 36157 3892 b 36157 2725 35473 1957 34421 1957 b 33391 1957 32707 2725 32707 ",
    "3892 b 32707 5059 33391 5827 34421 5827 c",
);

pub(crate) fn append(script: &mut String, dimensions: (u32, u32), start: Duration) {
    let (width, height) = dimensions;
    let end = format_ass_timecode(start + DURATION);
    let start = format_ass_timecode(start);
    let x = width / 2;
    let y = height / 2;
    let logo_scale = (f64::from(width) * 0.35).min(f64::from(height) * 0.9) / 579.0777 * 100.0;
    script.push_str(&format!(
        "Dialogue: 10,{start},{end},Cursor,,0,0,0,,\
         {{\\an7\\pos(0,0)\\bord0\\shad0\\1c&HFF1E2A&\\fad(500,0)\\p1}}\
         m 0 0 l {width} 0 {width} {height} 0 {height} c\n\
         Dialogue: 11,{start},{end},Cursor,,0,0,0,,\
         {{\\an5\\pos({x},{y})\\bord0\\shad0\\1c&HFFFFFF&\\fad(500,0)\
         \\fscx{logo_scale:.3}\\fscy{logo_scale:.3}\\p7}}{LOGO}\n"
    ));
}
