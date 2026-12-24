//! The parts of the kitty graphics protocol smd uses: upload a PNG once, give
//! it a virtual placement (`U=1`) and draw it as Unicode placeholder cells.
//!
//! Every command asks for no reply (`q=2`). Inside herdr the replies come from
//! herdr rather than the outer terminal, and a reply that reached the key
//! reader would be read as key presses. The one query, in [`probe`], is sent
//! and answered before the key reader starts.

mod diacritics;
pub mod shm;

use std::io::{self, Write};
use std::time::{Duration, Instant};

use ratatui::style::Color;

use crate::images::Uploaded;
use crate::theme::{self, Theme};
use diacritics::DIACRITICS;

/// The character every placeholder cell starts with.
pub const PLACEHOLDER: char = '\u{10EEEE}';

/// The most rows or columns a placeholder can address, one per diacritic.
pub const MAX_CELLS: u16 = DIACRITICS.len() as u16;

/// The largest image id the foreground colour can carry.
pub const MAX_ID: u32 = 0xFF_FFFF;

/// Base64 bytes per upload command, as the protocol asks.
const CHUNK: usize = 4096;

/// One placeholder cell: the cell at `row`, `col` of the image named by the
/// cell's foreground colour. Both diacritics are always written.
pub fn cell(row: u16, col: u16) -> String {
    [
        PLACEHOLDER,
        DIACRITICS[usize::from(row)],
        DIACRITICS[usize::from(col)],
    ]
    .into_iter()
    .collect()
}

/// The foreground colour that names image `id` on its placeholder cells.
pub fn colour(id: u32) -> Color {
    Color::Rgb((id >> 16) as u8, (id >> 8) as u8, id as u8)
}

/// Send a PNG to the terminal under `id`, without showing it.
pub fn upload(out: &mut impl Write, id: u32, png: &[u8]) -> io::Result<()> {
    let b64 = base64(png);
    let chunks: Vec<&[u8]> = b64.as_bytes().chunks(CHUNK).collect();
    if chunks.is_empty() {
        return write!(out, "\x1b_Ga=t,f=100,i={id},q=2;\x1b\\");
    }
    for (i, chunk) in chunks.iter().enumerate() {
        let more = u8::from(i + 1 < chunks.len());
        if i == 0 {
            write!(out, "\x1b_Ga=t,f=100,i={id},q=2,m={more};")?;
        } else {
            write!(out, "\x1b_Gm={more};")?;
        }
        out.write_all(chunk)?;
        out.write_all(b"\x1b\\")?;
    }
    Ok(())
}

/// Make the terminal draw the screen again without changing it: show the
/// cursor and hide it again, as it is always hidden.
pub fn repaint(out: &mut impl Write) -> io::Result<()> {
    out.write_all(b"\x1b[?25h\x1b[?25l")?;
    out.flush()
}

/// Send a PNG of `len` bytes held in the shared memory object `name` to the
/// terminal under `id`, as [`upload`] does. The terminal reads the object and
/// removes it.
pub fn upload_shared(out: &mut impl Write, id: u32, name: &str, len: usize) -> io::Result<()> {
    let name = base64(name.as_bytes());
    write!(out, "\x1b_Ga=t,f=100,t=s,S={len},i={id},q=2;{name}\x1b\\")
}

/// Place image `id` as a virtual placement `cols` by `rows` cells. Placing it
/// again replaces the old placement, so the data is never sent twice.
pub fn place(out: &mut impl Write, id: u32, cols: u16, rows: u16) -> io::Result<()> {
    write!(out, "\x1b_Ga=p,U=1,i={id},p=1,c={cols},r={rows},q=2\x1b\\")
}

/// Delete image `id` and free its data.
pub fn delete(out: &mut impl Write, id: u32) -> io::Result<()> {
    write!(out, "\x1b_Ga=d,d=I,i={id},q=2\x1b\\")
}

pub fn base64(data: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut s = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = u32::from(b[0]) << 16 | u32::from(b[1]) << 8 | u32::from(b[2]);
        for i in 0..4 {
            if i <= chunk.len() {
                s.push(TABLE[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                s.push('=');
            }
        }
    }
    s
}

/// How long to wait for the terminal to answer the start-up queries.
const REPLY_TIMEOUT: Duration = Duration::from_millis(300);

/// How much longer to wait for a terminal that has started to answer but has
/// not sent the DA1 reply by the timeout.
const LATE_REPLY_TIMEOUT: Duration = Duration::from_millis(500);

/// How long to wait for a graphics reply that comes after the DA1 reply.
/// herdr answers DA1 itself but passes the graphics query on to the outer
/// terminal, so its graphics reply comes second.
const GRAPHICS_GRACE: Duration = Duration::from_millis(100);

/// Cell size used when the terminal reports none.
const FALLBACK_CELL: (u16, u16) = (8, 16);

/// The image id the graphics query asks about. A query stores nothing.
const QUERY_ID: u32 = 31;

/// The image id the shared memory query asks about.
const SHM_QUERY_ID: u32 = 32;

/// The one RGB pixel the shared memory query sends.
const SHM_PIXEL: [u8; 3] = [0, 0, 0];

/// What the terminal said about itself at start-up.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Probe {
    /// The size of one cell in pixels, width then height.
    pub cell: (u16, u16),
    /// Whether the background is dark or light, if the terminal said.
    pub theme: Option<Theme>,
    /// The background colour, if the terminal said.
    pub background: Option<theme::Rgb>,
    /// The terminal answered the kitty graphics query.
    pub graphics: bool,
    /// The terminal read an image from shared memory, so it runs on this
    /// machine and images can go that way.
    pub shared_memory: bool,
    /// The terminal draws text larger with the text sizing protocol (OSC 66).
    pub text_sizing: bool,
}

/// Ask the terminal for its background colour with `OSC 11`, its cell size
/// with `CSI 16 t`, whether it knows the kitty graphics protocol and whether
/// it can read images from shared memory, and whether it can draw larger
/// text (see [`TEXT_SIZING_QUERIES`]).
///
/// The queries end with `CSI c` (DA1). Terminals answer in order, and nearly
/// all answer DA1, so the DA1 reply ends the wait: a terminal that sends it
/// without a graphics reply has no graphics. One that answers nothing is given
/// up on after a short timeout, and one that has started to answer by then is
/// given a little longer to send DA1. The cell size falls back to the pixel size the
/// tty reports. The queries are sent on the alternate screen, which is left
/// again before this returns. Call it before the key reader starts: it reads
/// the replies from the terminal itself.
///
/// The shared memory query names a one-pixel object made here. The terminal
/// removes it once read; it is removed here too, for a terminal that did not
/// read it, such as one on the other end of ssh. It is noted in `objects`
/// while it exists, so it can be removed if smd is stopped while stuck here.
pub fn probe(objects: &Uploaded) -> Probe {
    let object = shm::create(&SHM_PIXEL).ok();
    if let Some(name) = &object {
        objects.set_object(name, true);
    }
    let reply = query(object.as_deref()).unwrap_or_default();
    if let Some(name) = &object {
        shm::unlink(name);
        objects.set_object(name, false);
    }
    Probe {
        cell: parse_cell_reply(&reply)
            .or_else(window_cell_size)
            .unwrap_or(FALLBACK_CELL),
        theme: theme::parse_background_reply(&reply),
        background: theme::parse_background_colour(&reply),
        graphics: parse_graphics_reply(&reply),
        shared_memory: object.is_some() && parse_shm_reply(&reply),
        text_sizing: parse_text_sizing_reply(&reply),
    }
}

fn window_cell_size() -> Option<(u16, u16)> {
    cell_size(ratatui::crossterm::terminal::window_size().ok()?)
}

/// The size of one cell in the window `size` reports, if it reports pixels.
fn cell_size(size: ratatui::crossterm::terminal::WindowSize) -> Option<(u16, u16)> {
    if size.columns == 0 || size.rows == 0 {
        return None;
    }
    let cell = (size.width / size.columns, size.height / size.rows);
    (cell.0 > 0 && cell.1 > 0).then_some(cell)
}

/// The text sizing protocol's own test, as its spec describes: from the
/// top left, the cursor's place (`CSI 6 n`), then its place after a space
/// drawn two columns wide (`w=2`), then after a space drawn twice the size
/// (`s=2`). A terminal that draws both moves the cursor two columns each
/// time; one that does not know OSC 66, such as Ghostty, which reads it and
/// drops it, does not.
const TEXT_SIZING_QUERIES: &str =
    "\x1b[H\x1b[6n\x1b]66;w=2; \x1b\\\x1b[6n\x1b]66;s=2; \x1b\\\x1b[6n";

/// The queries, in the order the replies are read. With `shm`, the name of
/// an object holding [`SHM_PIXEL`], they ask whether the terminal can read it.
fn queries(shm: Option<&str>) -> String {
    let shm = shm.map_or(String::new(), |name| {
        let name = base64(name.as_bytes());
        let size = SHM_PIXEL.len();
        format!("\x1b_Gi={SHM_QUERY_ID},s=1,v=1,a=q,t=s,f=24,S={size};{name}\x1b\\")
    });
    format!(
        "\x1b]11;?\x1b\\\x1b[16t\x1b_Gi={QUERY_ID},s=1,v=1,a=q,t=d,f=24;AAAA\x1b\\{shm}{TEXT_SIZING_QUERIES}\x1b[c"
    )
}

/// The terminal's replies to the start-up queries, read until the DA1 reply.
#[cfg(unix)]
fn query(shm: Option<&str>) -> Option<Vec<u8>> {
    use ratatui::crossterm::terminal;

    // SAFETY: isatty only looks at the descriptor.
    let stdin_is_terminal = unsafe { libc::isatty(libc::STDIN_FILENO) } == 1;
    // With the markdown piped in, the replies come on the terminal itself.
    let tty = if stdin_is_terminal {
        None
    } else {
        Some(std::fs::File::open("/dev/tty").ok()?)
    };
    let fd = tty
        .as_ref()
        .map_or(libc::STDIN_FILENO, std::os::fd::AsRawFd::as_raw_fd);
    let was_raw = terminal::is_raw_mode_enabled().ok()?;
    if !was_raw {
        terminal::enable_raw_mode().ok()?;
    }
    let reply = exchange(
        &mut io::stdout(),
        |left| read_chunk(fd, left),
        REPLY_TIMEOUT,
        LATE_REPLY_TIMEOUT,
        GRAPHICS_GRACE,
        shm,
    );
    if !was_raw {
        let _ = terminal::disable_raw_mode();
    }
    Some(reply)
}

/// Send the queries to `out` and read the replies with `read` until the DA1
/// reply or until `timeout` has passed since they were sent. A terminal that
/// has started to answer by then is waited for up to `late` longer, and
/// graphics replies that come after the DA1 reply up to `grace` longer.
/// `read` is given the time left and returns `None` when nothing came in
/// that time or the input ended.
#[cfg(unix)]
fn exchange(
    out: &mut impl Write,
    mut read: impl FnMut(Duration) -> Option<Vec<u8>>,
    timeout: Duration,
    late: Duration,
    grace: Duration,
    shm: Option<&str>,
) -> Vec<u8> {
    // On the alternate screen, so a terminal that prints the graphics query
    // as text (Terminal.app does) leaves nothing behind once it is left.
    let sent = write!(out, "\x1b[?1049h{}", queries(shm))
        .and_then(|()| out.flush())
        .is_ok();
    let mut reply = Vec::new();
    if sent {
        reply = read_replies(reply, Instant::now() + timeout, has_da1_reply, &mut read);
    }
    // A slow terminal, over ssh say, is given a little longer once it has
    // started to answer, so its last replies are read here and do not reach
    // the key reader as key presses.
    if !reply.is_empty() && !has_da1_reply(&reply) {
        reply = read_replies(reply, Instant::now() + late, has_da1_reply, &mut read);
    }
    // Graphics replies may still follow DA1, as in herdr.
    let graphics_done = |buf: &[u8]| {
        parse_graphics_reply(buf) && (shm.is_none() || graphics_reply(buf, SHM_QUERY_ID).is_some())
    };
    if has_da1_reply(&reply) && !graphics_done(&reply) {
        reply = read_replies(reply, Instant::now() + grace, graphics_done, &mut read);
    }
    let _ = out.write_all(b"\x1b[?1049l").and_then(|()| out.flush());
    reply
}

/// Add chunks from `next` to `buf` until `done` says it holds the reply
/// waited for or `deadline` passes. `next` is given the time left and returns
/// `None` when nothing came in that time or the input ended.
fn read_replies(
    mut buf: Vec<u8>,
    deadline: Instant,
    done: impl Fn(&[u8]) -> bool,
    mut next: impl FnMut(Duration) -> Option<Vec<u8>>,
) -> Vec<u8> {
    while !done(&buf) {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        let Some(chunk) = next(left) else {
            break;
        };
        buf.extend_from_slice(&chunk);
    }
    buf
}

/// The bytes waiting on `fd`, waiting up to `left` for some to arrive. A
/// signal, such as a window resize, does not end the wait.
#[cfg(unix)]
fn read_chunk(fd: libc::c_int, left: Duration) -> Option<Vec<u8>> {
    let deadline = Instant::now() + left;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match readable(fd, left.max(Duration::from_millis(1))) {
            Ok(true) => {}
            Err(err) if err.kind() == io::ErrorKind::Interrupted && !left.is_zero() => continue,
            _ => return None,
        }
        let mut chunk = [0u8; 256];
        // SAFETY: reads at most chunk.len() bytes into chunk.
        let n = unsafe { libc::read(fd, chunk.as_mut_ptr().cast(), chunk.len()) };
        if n < 0 && interrupted() {
            continue;
        }
        if n <= 0 {
            return None;
        }
        return Some(chunk[..n as usize].to_vec());
    }
}

/// Whether `fd` has input waiting, or has ended, within `wait`. Asked with
/// select, as poll on macOS does not work with terminals, and the replies
/// come on /dev/tty when the markdown is piped in. A descriptor too high for
/// select is asked with poll.
#[cfg(unix)]
pub(crate) fn readable(fd: libc::c_int, wait: Duration) -> io::Result<bool> {
    if fd < 0 {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    if fd >= libc::FD_SETSIZE as libc::c_int {
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let ms = wait.as_millis().min(libc::c_int::MAX as u128) as libc::c_int;
        // SAFETY: one valid pollfd for the duration of the call.
        let ready = unsafe { libc::poll(&raw mut pfd, 1, ms) };
        if ready < 0 {
            return Err(io::Error::last_os_error());
        }
        return Ok(ready > 0);
    }
    let mut wait = libc::timeval {
        tv_sec: wait.as_secs() as libc::time_t,
        tv_usec: wait.subsec_micros() as libc::suseconds_t,
    };
    // SAFETY: a zeroed fd_set is valid and fd is below FD_SETSIZE; select
    // only looks at the descriptor and writes to the set and the timeval.
    let ready = unsafe {
        let mut set: libc::fd_set = std::mem::zeroed();
        libc::FD_ZERO(&raw mut set);
        libc::FD_SET(fd, &raw mut set);
        libc::select(
            fd + 1,
            &raw mut set,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &raw mut wait,
        )
    };
    if ready < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(ready > 0)
}

/// Whether the last system call failed because a signal interrupted it.
#[cfg(unix)]
pub fn interrupted() -> bool {
    io::Error::last_os_error().kind() == io::ErrorKind::Interrupted
}

#[cfg(not(unix))]
fn query(_: Option<&str>) -> Option<Vec<u8>> {
    None
}

/// Whether `buf` holds the DA1 reply, `CSI ? ... c`.
fn has_da1_reply(buf: &[u8]) -> bool {
    let text = String::from_utf8_lossy(buf);
    text.split("\x1b[?").skip(1).any(|reply| {
        reply
            .find(|c: char| !(c.is_ascii_digit() || c == ';'))
            .is_some_and(|end| reply[end..].starts_with('c'))
    })
}

/// Whether `buf` holds a reply to the graphics query, `APC G i=31;... ST`.
/// An error reply counts too: the terminal still knows the protocol.
fn parse_graphics_reply(buf: &[u8]) -> bool {
    graphics_reply(buf, QUERY_ID).is_some()
}

/// Whether `buf` holds an `OK` reply to the shared memory query. An error
/// reply, such as from a terminal on another machine that has no such
/// object, means no.
fn parse_shm_reply(buf: &[u8]) -> bool {
    graphics_reply(buf, SHM_QUERY_ID).as_deref() == Some("OK")
}

/// The message of the first graphics reply in `buf` about image `id`,
/// `APC G i=id;message ST`.
fn graphics_reply(buf: &[u8], id: u32) -> Option<String> {
    let text = String::from_utf8_lossy(buf);
    let id = format!("i={id}");
    text.split("\x1b_G").skip(1).find_map(|reply| {
        let (keys, rest) = reply.split_once(';').unwrap_or((reply, ""));
        if !keys.split(',').any(|key| key == id) {
            return None;
        }
        Some(rest.split('\x1b').next().unwrap_or("").to_string())
    })
}

/// Whether the replies to [`TEXT_SIZING_QUERIES`] say the terminal draws
/// larger text: the first three cursor reports are each two columns on from
/// the last.
fn parse_text_sizing_reply(buf: &[u8]) -> bool {
    let cols = cursor_columns(buf);
    let two_on = |a: u32, b| a.checked_add(2) == Some(b);
    matches!(cols[..], [a, b, c, ..] if two_on(a, b) && two_on(b, c))
}

/// The columns in the cursor reports, `CSI row ; col R`, in `buf`.
fn cursor_columns(buf: &[u8]) -> Vec<u32> {
    let text = String::from_utf8_lossy(buf);
    text.split("\x1b[")
        .skip(1)
        .filter_map(|reply| {
            let (row, rest) = reply.split_once(';')?;
            let (col, _) = rest.split_once('R')?;
            let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
            (digits(row) && digits(col)).then(|| col.parse().ok())?
        })
        .collect()
}

/// Find the reply to `CSI 16 t`, `CSI 6 ; height ; width t`, in what the
/// terminal sent back.
fn parse_cell_reply(buf: &[u8]) -> Option<(u16, u16)> {
    let text = String::from_utf8_lossy(buf);
    for reply in text.split("\x1b[6;").skip(1) {
        let Some(end) = reply.find('t') else {
            continue;
        };
        let mut parts = reply[..end].split(';');
        let (Some(h), Some(w), None) = (parts.next(), parts.next(), parts.next()) else {
            continue;
        };
        if let (Ok(h), Ok(w)) = (h.parse::<u16>(), w.parse::<u16>())
            && h > 0
            && w > 0
        {
            return Some((w, h));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fuzz;
    use unicode_width::UnicodeWidthStr;

    #[test]
    fn base64_matches_rfc4648_vectors() {
        let cases = [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foobar", "Zm9vYmFy"),
        ];
        for (input, want) in cases {
            assert_eq!(base64(input.as_bytes()), want);
        }
    }

    #[test]
    fn cells_carry_both_diacritics_and_are_one_column() {
        assert_eq!(cell(0, 0), "\u{10EEEE}\u{0305}\u{0305}");
        assert_eq!(cell(2, 1), "\u{10EEEE}\u{030E}\u{030D}");
        // Every row and column the table covers makes a single-width cell.
        for n in 0..MAX_CELLS {
            assert_eq!(cell(n, MAX_CELLS - 1 - n).width(), 1, "cell {n}");
        }
    }

    #[test]
    fn colour_carries_the_id() {
        assert_eq!(colour(0x12_34_56), Color::Rgb(0x12, 0x34, 0x56));
    }

    #[test]
    fn upload_is_chunked_png_with_no_replies() {
        let data = vec![7u8; 3 * CHUNK / 4 + 1];
        let mut out = Vec::new();
        upload(&mut out, 42, &data).unwrap();
        let out = String::from_utf8(out).unwrap();
        let commands: Vec<&str> = out.split("\x1b\\").filter(|c| !c.is_empty()).collect();
        assert_eq!(commands.len(), 2);
        assert!(commands[0].starts_with("\x1b_Ga=t,f=100,i=42,q=2,m=1;"));
        assert!(commands[1].starts_with("\x1b_Gm=0;"));
        let sent: String = commands
            .iter()
            .map(|c| &c[c.find(';').unwrap() + 1..])
            .collect();
        assert_eq!(sent, base64(&data));
    }

    #[test]
    fn place_and_delete_commands() {
        let mut out = Vec::new();
        place(&mut out, 9, 30, 4).unwrap();
        delete(&mut out, 9).unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "\x1b_Ga=p,U=1,i=9,p=1,c=30,r=4,q=2\x1b\\\x1b_Ga=d,d=I,i=9,q=2\x1b\\"
        );
    }

    #[test]
    fn cell_reply_is_found_among_other_bytes() {
        assert_eq!(parse_cell_reply(b"\x1b[6;34;17t\x1b[0n"), Some((17, 34)));
        assert_eq!(parse_cell_reply(b"j\x1b[6;16;8tk\x1b[0n"), Some((8, 16)));
        assert_eq!(parse_cell_reply(b"\x1b[0n"), None);
        assert_eq!(parse_cell_reply(b"\x1b[6;0;0t"), None);
        assert_eq!(parse_cell_reply(b"\x1b[6;34"), None);
    }

    #[test]
    fn graphics_reply_is_found_by_its_id() {
        let kitty = b"\x1b[6;34;17t\x1b_Gi=31;OK\x1b\\\x1b[?62;22c";
        assert!(parse_graphics_reply(kitty));
        assert!(parse_graphics_reply(b"\x1b_Gi=31;ENOTSUPPORTED:x\x1b\\"));
        // DA1 alone: no graphics.
        assert!(!parse_graphics_reply(b"\x1b[6;34;17t\x1b[?1;2c"));
        assert!(!parse_graphics_reply(b"\x1b_Gi=310;OK\x1b\\"));
        assert!(!parse_graphics_reply(b""));
    }

    #[test]
    fn da1_reply_ends_the_wait() {
        assert!(has_da1_reply(b"\x1b[?62;22c"));
        assert!(has_da1_reply(b"\x1b_Gi=31;OK\x1b\\\x1b[?1;2c"));
        assert!(has_da1_reply(b"\x1b[?6c"));
        assert!(!has_da1_reply(b"\x1b[?62;22"));
        assert!(!has_da1_reply(b"\x1b[6;34;17t"));
        assert!(!has_da1_reply(b"\x1b[?1;2t"));
    }

    #[test]
    fn queries_end_with_da1() {
        assert_eq!(
            queries(None),
            "\x1b]11;?\x1b\\\x1b[16t\x1b_Gi=31,s=1,v=1,a=q,t=d,f=24;AAAA\x1b\\\
             \x1b[H\x1b[6n\x1b]66;w=2; \x1b\\\x1b[6n\x1b]66;s=2; \x1b\\\x1b[6n\x1b[c"
        );
    }

    #[test]
    fn the_shared_memory_query_follows_the_graphics_query() {
        assert_eq!(
            queries(Some("/smd-1-0")),
            "\x1b]11;?\x1b\\\x1b[16t\x1b_Gi=31,s=1,v=1,a=q,t=d,f=24;AAAA\x1b\\\
             \x1b_Gi=32,s=1,v=1,a=q,t=s,f=24,S=3;L3NtZC0xLTA=\x1b\\\
             \x1b[H\x1b[6n\x1b]66;w=2; \x1b\\\x1b[6n\x1b]66;s=2; \x1b\\\x1b[6n\x1b[c"
        );
    }

    #[test]
    fn shared_memory_needs_an_ok_reply() {
        let kitty = b"\x1b_Gi=31;OK\x1b\\\x1b_Gi=32;OK\x1b\\\x1b[?62;22c";
        assert!(parse_shm_reply(kitty));
        assert!(parse_graphics_reply(kitty));
        // A terminal on another machine has no such object.
        let ssh = b"\x1b_Gi=31;OK\x1b\\\x1b_Gi=32;ENOENT:Failed to open shm\x1b\\\x1b[?62c";
        assert!(!parse_shm_reply(ssh));
        assert!(parse_graphics_reply(ssh));
        assert!(!parse_shm_reply(b"\x1b_Gi=31;OK\x1b\\\x1b[?62c"));
        assert!(!parse_shm_reply(b"\x1b_Gi=320;OK\x1b\\"));
        assert!(!parse_shm_reply(b"\x1b_Gi=32;OKAY\x1b\\"));
        // Cut off before the reply ends: the message so far is all of it.
        assert!(parse_shm_reply(b"\x1b_Gi=32;OK"));
        assert!(!parse_shm_reply(b"\x1b_Gi=32"));
        assert!(!parse_shm_reply(b""));
    }

    #[test]
    fn upload_shared_names_the_object() {
        let mut out = Vec::new();
        upload_shared(&mut out, 42, "/smd-1-0", 1234).unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "\x1b_Ga=t,f=100,t=s,S=1234,i=42,q=2;L3NtZC0xLTA=\x1b\\"
        );
    }

    #[test]
    fn text_sizing_is_found_by_where_the_cursor_moved() {
        // kitty: two columns for w=2, two more for s=2, among the others.
        let kitty = b"\x1b]11;rgb:0000/0000/0000\x1b\\\x1b[6;34;17t\x1b_Gi=31;OK\x1b\\\
                      \x1b[1;1R\x1b[1;3R\x1b[1;5R\x1b[?62;22c";
        assert!(parse_text_sizing_reply(kitty));
        // Split across reads, as replies can be.
        let (buf, _) = replies(&[b"\x1b[1;1R\x1b[1", b";3R\x1b[1;5", b"R\x1b[?62c"]);
        assert!(parse_text_sizing_reply(&buf));
    }

    #[test]
    fn text_sizing_is_not_found_without_both_moves() {
        let no = [
            // Ghostty reads OSC 66 and drops it: the cursor stays put.
            &b"\x1b[6;34;17t\x1b_Gi=31;OK\x1b\\\x1b[1;1R\x1b[1;1R\x1b[1;1R\x1b[?1;2c"[..],
            // Widths but not sizes, as foot has.
            b"\x1b[1;1R\x1b[1;3R\x1b[1;4R\x1b[?62c",
            // The space printed as plain text.
            b"\x1b[1;1R\x1b[1;2R\x1b[1;3R\x1b[?62c",
            // No cursor reports, or too few.
            b"\x1b[6;34;17t\x1b[?62c",
            b"\x1b[1;1R\x1b[1;3R",
            // Columns no terminal has.
            b"\x1b[1;4294967295R\x1b[1;1R\x1b[1;3R\x1b[?62c",
            b"\x1b[1;1R\x1b[1;3R\x1b[1;4294967295R\x1b[?62c",
            b"\x1b[1;4294967293R\x1b[1;4294967295R\x1b[1;1R\x1b[?62c",
            b"",
        ];
        for reply in no {
            assert!(!parse_text_sizing_reply(reply), "{reply:?}");
        }
    }

    #[test]
    fn cursor_reports_are_told_from_other_replies() {
        let buf = b"\x1b[6;34;17t\x1b[?62;22c\x1b[12;40R\x1b[;3R\x1b[1;xR\x1b[2;7R";
        assert_eq!(cursor_columns(buf), vec![40, 7]);
    }

    #[test]
    fn cell_size_divides_the_window_by_its_cells() {
        use ratatui::crossterm::terminal::WindowSize;
        let size = |columns, rows, width, height| WindowSize {
            rows,
            columns,
            width,
            height,
        };
        assert_eq!(cell_size(size(80, 24, 640, 384)), Some((8, 16)));
        assert_eq!(cell_size(size(100, 30, 1705, 1023)), Some((17, 34)));
        // No cells, no pixels, or fewer pixels than cells: no size.
        assert_eq!(cell_size(size(0, 24, 640, 384)), None);
        assert_eq!(cell_size(size(80, 0, 640, 384)), None);
        assert_eq!(cell_size(size(80, 24, 0, 0)), None);
        assert_eq!(cell_size(size(80, 24, 79, 384)), None);
        assert_eq!(cell_size(size(80, 24, 640, 23)), None);
    }

    /// Feed `chunks` to `read_replies` one per call, then nothing, and say
    /// how many chunks it asked for.
    fn replies(chunks: &[&[u8]]) -> (Vec<u8>, usize) {
        let mut calls = 0;
        let buf = read_replies(
            Vec::new(),
            Instant::now() + REPLY_TIMEOUT,
            has_da1_reply,
            |left| {
                assert!(!left.is_zero() && left <= REPLY_TIMEOUT);
                calls += 1;
                chunks.get(calls - 1).map(|c| c.to_vec())
            },
        );
        (buf, calls)
    }

    #[test]
    fn replies_are_read_until_da1() {
        let kitty: &[u8] =
            b"\x1b]11;rgb:0000/0000/0000\x1b\\\x1b[6;34;17t\x1b_Gi=31;OK\x1b\\\x1b[?62;22c";
        let (buf, calls) = replies(&[kitty, b"after"]);
        assert_eq!((buf.as_slice(), calls), (kitty, 1));
    }

    #[test]
    fn replies_split_across_reads_are_joined() {
        let (buf, calls) = replies(&[
            b"\x1b[6;3",
            b"4;17t\x1b_Gi=3",
            b"1;OK\x1b\\\x1b[?6",
            b"2;22c",
            b"after",
        ]);
        assert_eq!(calls, 4);
        assert_eq!(parse_cell_reply(&buf), Some((17, 34)));
        assert!(parse_graphics_reply(&buf));
        assert!(has_da1_reply(&buf));
    }

    #[test]
    fn da1_alone_ends_the_wait() {
        let (buf, calls) = replies(&[b"\x1b[?1;2c", b"after"]);
        assert_eq!((buf.as_slice(), calls), (&b"\x1b[?1;2c"[..], 1));
        assert!(!parse_graphics_reply(&buf));
        assert_eq!(parse_cell_reply(&buf), None);
    }

    #[test]
    fn garbage_before_the_replies_is_kept_and_skipped() {
        let (buf, calls) = replies(&[b"jk\x1b[A\x1b[?1;2", b"t", b"\x1b[6;16;8t\x1b[?6c"]);
        assert_eq!(calls, 3);
        assert_eq!(parse_cell_reply(&buf), Some((8, 16)));
        assert!(!parse_graphics_reply(&buf));
    }

    #[test]
    fn replies_after_da1_are_not_waited_for() {
        // Waiting for DA1 stops at DA1: a graphics reply in a later read is
        // left for exchange's grace wait, one in the same read is kept.
        let (buf, calls) = replies(&[b"\x1b[?62c", b"\x1b_Gi=31;OK\x1b\\"]);
        assert_eq!(calls, 1);
        assert!(!parse_graphics_reply(&buf));
        let (buf, _) = replies(&[b"\x1b[?62c\x1b_Gi=31;OK\x1b\\\x1b[6;16;8t"]);
        assert!(parse_graphics_reply(&buf));
        assert_eq!(parse_cell_reply(&buf), Some((8, 16)));
    }

    #[test]
    fn no_reply_gives_up() {
        // Nothing within the time left, or the input ended.
        let (buf, calls) = replies(&[]);
        assert_eq!((buf, calls), (Vec::new(), 1));
        let (buf, calls) = replies(&[b"\x1b[6;16;8t"]);
        assert_eq!((buf.as_slice(), calls), (&b"\x1b[6;16;8t"[..], 2));
    }

    #[test]
    fn a_passed_deadline_reads_nothing() {
        let buf = read_replies(Vec::new(), Instant::now(), has_da1_reply, |_| {
            panic!("read after the deadline")
        });
        assert!(buf.is_empty());
    }

    #[test]
    fn replies_stop_at_the_deadline() {
        // Input that never ends and never holds DA1 is cut off by the clock.
        let start = Instant::now();
        let buf = read_replies(
            Vec::new(),
            start + Duration::from_millis(20),
            has_da1_reply,
            |_| {
                std::thread::sleep(Duration::from_millis(2));
                Some(b"x".to_vec())
            },
        );
        assert!(!buf.is_empty());
        assert!(start.elapsed() >= Duration::from_millis(20));
    }

    /// A pipe holding `input`, its write end closed when `close` is set.
    #[cfg(unix)]
    struct Pipe {
        read: libc::c_int,
        write: Option<libc::c_int>,
    }

    #[cfg(unix)]
    impl Pipe {
        fn new(input: &[u8], close: bool) -> Pipe {
            let mut fds = [0; 2];
            // SAFETY: pipe writes two descriptors into fds.
            assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
            // SAFETY: writes input.len() bytes from input; a pipe buffer
            // holds far more than these tests send.
            let n = unsafe { libc::write(fds[1], input.as_ptr().cast(), input.len()) };
            assert_eq!(n, input.len() as isize);
            let mut pipe = Pipe {
                read: fds[0],
                write: Some(fds[1]),
            };
            if close {
                pipe.close_write();
            }
            pipe
        }

        fn close_write(&mut self) {
            if let Some(fd) = self.write.take() {
                // SAFETY: fd is open and owned by this pipe.
                unsafe { libc::close(fd) };
            }
        }
    }

    #[cfg(unix)]
    impl Drop for Pipe {
        fn drop(&mut self) {
            self.close_write();
            // SAFETY: the read end is open and owned by this pipe.
            unsafe { libc::close(self.read) };
        }
    }

    #[cfg(unix)]
    #[test]
    fn read_chunk_reads_what_is_waiting_in_pieces() {
        let input: Vec<u8> = (0..300).map(|i| i as u8).collect();
        let pipe = Pipe::new(&input, true);
        let first = read_chunk(pipe.read, REPLY_TIMEOUT).unwrap();
        assert_eq!(first, input[..256]);
        let second = read_chunk(pipe.read, REPLY_TIMEOUT).unwrap();
        assert_eq!(second, input[256..]);
        // The write end is closed: the input has ended.
        assert_eq!(read_chunk(pipe.read, REPLY_TIMEOUT), None);
    }

    #[cfg(unix)]
    #[test]
    fn read_chunk_reads_a_descriptor_too_high_for_select() {
        // A parent that leaves many descriptors open can give /dev/tty one at
        // or above FD_SETSIZE, which select cannot wait on.
        let high = libc::FD_SETSIZE as libc::c_int + 10;
        // SAFETY: a zeroed rlimit is valid; getrlimit and setrlimit only
        // read and write it.
        unsafe {
            let mut limit: libc::rlimit = std::mem::zeroed();
            libc::getrlimit(libc::RLIMIT_NOFILE, &raw mut limit);
            if limit.rlim_cur <= high as libc::rlim_t {
                limit.rlim_cur = limit.rlim_max.min(high as libc::rlim_t + 1);
                libc::setrlimit(libc::RLIMIT_NOFILE, &raw const limit);
            }
        }
        let pipe = Pipe::new(b"\x1b[?62c", true);
        // SAFETY: duplicates an open descriptor onto an unused number.
        if unsafe { libc::dup2(pipe.read, high) } != high {
            return; // The limit cannot be raised here.
        }
        let chunk = read_chunk(high, REPLY_TIMEOUT);
        // SAFETY: high was opened just above and is closed once.
        unsafe { libc::close(high) };
        assert_eq!(chunk.as_deref(), Some(&b"\x1b[?62c"[..]));
    }

    #[cfg(unix)]
    #[test]
    fn read_chunk_gives_up_when_nothing_comes() {
        let pipe = Pipe::new(b"", false);
        assert_eq!(read_chunk(pipe.read, Duration::from_millis(1)), None);
    }

    #[cfg(unix)]
    #[test]
    fn exchange_sends_the_queries_on_the_alternate_screen() {
        let reply = b"\x1b]11;rgb:ffff/ffff/ffff\x1b\\\x1b[6;34;17t\x1b_Gi=31;OK\x1b\\\x1b[?62;22c";
        // Left open, so only the DA1 reply can end the wait in time.
        let pipe = Pipe::new(reply, false);
        let mut out = Vec::new();
        let timeout = Duration::from_secs(10);
        let start = Instant::now();
        assert_eq!(
            exchange(
                &mut out,
                |left| read_chunk(pipe.read, left),
                timeout,
                LATE_REPLY_TIMEOUT,
                GRAPHICS_GRACE,
                None
            ),
            reply
        );
        assert!(start.elapsed() < timeout);
        assert_eq!(
            String::from_utf8(out).unwrap(),
            format!("\x1b[?1049h{}\x1b[?1049l", queries(None))
        );
    }

    /// A grace far longer than the late replies below take, so a busy test
    /// machine that wakes the writer late does not fail them. The wait ends
    /// as soon as the replies are in.
    #[cfg(unix)]
    const LONG_GRACE: Duration = Duration::from_secs(10);

    /// A terminal that answers each read with the next of `chunks`, `None`
    /// standing for a wait in which nothing came, and notes in `waits` how
    /// long each read was given. It answers nothing once the chunks run out.
    #[cfg(unix)]
    fn scripted<'a>(
        chunks: &'a [Option<&'a [u8]>],
        waits: &'a mut Vec<Duration>,
    ) -> impl FnMut(Duration) -> Option<Vec<u8>> + 'a {
        move |left| {
            let chunk = chunks.get(waits.len()).copied().flatten();
            waits.push(left);
            chunk.map(<[u8]>::to_vec)
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_slow_terminals_late_replies_are_read() {
        // The cell size comes in time, DA1 only after the timeout (the
        // `None`): DA1 is still read here, not by the key reader.
        let chunks: [Option<&[u8]>; 3] = [Some(b"\x1b[6;16;8t"), None, Some(b"\x1b[?62c")];
        let mut waits = Vec::new();
        let reply = exchange(
            &mut Vec::new(),
            scripted(&chunks, &mut waits),
            LONG_GRACE,
            LONG_GRACE / 2,
            GRAPHICS_GRACE,
            None,
        );
        assert_eq!(reply, b"\x1b[6;16;8t\x1b[?62c");
        // DA1 was read in the late wait, and every reply was read.
        assert!(waits[2] <= LONG_GRACE / 2);
        assert!(waits.len() <= chunks.len() + 1);
        // After DA1, the wait for a graphics reply is the real grace.
        assert!(waits[chunks.len()..].iter().all(|&w| w <= GRAPHICS_GRACE));
    }

    #[cfg(unix)]
    #[test]
    fn a_graphics_reply_after_da1_is_read() {
        // herdr answers DA1 itself and the graphics reply comes later, from
        // the outer terminal: it is read here, not by the key reader.
        let pipe = Pipe::new(b"\x1b[6;16;8t\x1b[?62;22c", false);
        let write = pipe.write.unwrap();
        let terminal = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(25));
            let reply = b"\x1b_Gi=31;OK\x1b\\";
            // SAFETY: writes the reply from a live buffer to an open pipe.
            unsafe { libc::write(write, reply.as_ptr().cast(), reply.len()) };
        });
        let reply = exchange(
            &mut Vec::new(),
            |left| read_chunk(pipe.read, left),
            REPLY_TIMEOUT,
            LATE_REPLY_TIMEOUT,
            LONG_GRACE,
            None,
        );
        terminal.join().unwrap();
        assert!(parse_graphics_reply(&reply));
        assert_eq!(read_chunk(pipe.read, Duration::from_millis(1)), None);
    }

    #[cfg(unix)]
    #[test]
    fn a_shared_memory_reply_after_da1_is_read() {
        // As in herdr: both graphics replies come after DA1, the shared
        // memory one last. The wait goes on until it is read.
        let pipe = Pipe::new(b"\x1b[?62;22c\x1b_Gi=31;OK\x1b\\", false);
        let write = pipe.write.unwrap();
        let terminal = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(25));
            let reply = b"\x1b_Gi=32;OK\x1b\\";
            // SAFETY: writes the reply from a live buffer to an open pipe.
            unsafe { libc::write(write, reply.as_ptr().cast(), reply.len()) };
        });
        let mut out = Vec::new();
        let reply = exchange(
            &mut out,
            |left| read_chunk(pipe.read, left),
            REPLY_TIMEOUT,
            LATE_REPLY_TIMEOUT,
            LONG_GRACE,
            Some("/smd-1-0"),
        );
        terminal.join().unwrap();
        assert!(parse_shm_reply(&reply));
        assert_eq!(read_chunk(pipe.read, Duration::from_millis(1)), None);
        assert_eq!(
            String::from_utf8(out).unwrap(),
            format!("\x1b[?1049h{}\x1b[?1049l", queries(Some("/smd-1-0")))
        );
    }

    #[cfg(unix)]
    #[test]
    fn da1_without_graphics_waits_only_the_grace() {
        let chunks: [Option<&[u8]>; 1] = [Some(b"\x1b[?62c")];
        let mut waits = Vec::new();
        let reply = exchange(
            &mut Vec::new(),
            scripted(&chunks, &mut waits),
            LONG_GRACE,
            LONG_GRACE,
            GRAPHICS_GRACE,
            None,
        );
        assert_eq!(reply, b"\x1b[?62c");
        // Once DA1 is in, one read at most, given no longer than the grace.
        assert!(waits.len() <= chunks.len() + 1);
        assert!(waits[chunks.len()..].iter().all(|&w| w <= GRAPHICS_GRACE));
    }

    #[cfg(unix)]
    #[test]
    fn exchange_gives_up_on_a_silent_terminal() {
        // Only the outcome is checked, not the time.
        let pipe = Pipe::new(b"", false);
        let mut out = Vec::new();
        assert!(
            exchange(
                &mut out,
                |left| read_chunk(pipe.read, left),
                Duration::from_millis(20),
                LATE_REPLY_TIMEOUT,
                GRAPHICS_GRACE,
                None
            )
            .is_empty()
        );
        assert!(out.ends_with(b"\x1b[?1049l"));
    }

    #[cfg(unix)]
    #[test]
    fn a_signal_does_not_end_the_wait() {
        // A window resize (SIGWINCH) while the probe waits interrupts poll.
        // SIGUSR1 stands in for it, with a handler that does nothing and
        // without SA_RESTART, as with any handler.
        extern "C" fn ignore(_: libc::c_int) {}
        // SAFETY: a zeroed sigaction is valid; the handler is async-signal
        // safe as it does nothing. The old handler is put back below.
        let old = unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = ignore as extern "C" fn(libc::c_int) as libc::sighandler_t;
            let mut old: libc::sigaction = std::mem::zeroed();
            assert_eq!(
                libc::sigaction(libc::SIGUSR1, &raw const action, &raw mut old),
                0
            );
            old
        };
        let pipe = Pipe::new(b"", false);
        let write = pipe.write.unwrap();
        // SAFETY: pthread_self has no preconditions.
        let waiting = unsafe { libc::pthread_self() } as usize;
        let terminal = std::thread::spawn(move || {
            // Several signals, so some land while the probe is in poll.
            for _ in 0..10 {
                std::thread::sleep(Duration::from_millis(10));
                // SAFETY: the waiting thread is alive until this thread is
                // joined.
                unsafe { libc::pthread_kill(waiting as libc::pthread_t, libc::SIGUSR1) };
            }
            // SAFETY: writes the reply from a live buffer to an open pipe.
            unsafe { libc::write(write, b"\x1b[?62c".as_ptr().cast(), 6) };
        });
        let reply = exchange(
            &mut Vec::new(),
            |left| read_chunk(pipe.read, left),
            Duration::from_secs(10),
            LATE_REPLY_TIMEOUT,
            GRAPHICS_GRACE,
            None,
        );
        terminal.join().unwrap();
        // SAFETY: puts back the handler saved above.
        unsafe { libc::sigaction(libc::SIGUSR1, &raw const old, std::ptr::null_mut()) };
        assert_eq!(reply, b"\x1b[?62c");
    }

    /// A writer that fails every write.
    #[cfg(unix)]
    struct Broken;

    #[cfg(unix)]
    impl Write for Broken {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Err(io::ErrorKind::BrokenPipe.into())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[cfg(unix)]
    #[test]
    fn exchange_reads_nothing_when_the_queries_cannot_be_sent() {
        // The replies would be there, but no query went out to ask for them.
        let pipe = Pipe::new(b"\x1b[?62c", true);
        assert!(
            exchange(
                &mut Broken,
                |left| read_chunk(pipe.read, left),
                REPLY_TIMEOUT,
                LATE_REPLY_TIMEOUT,
                GRAPHICS_GRACE,
                None
            )
            .is_empty()
        );
        assert_eq!(
            read_chunk(pipe.read, REPLY_TIMEOUT).as_deref(),
            Some(&b"\x1b[?62c"[..])
        );
    }

    #[test]
    fn an_empty_upload_is_one_command() {
        let mut out = Vec::new();
        upload(&mut out, 5, &[]).unwrap();
        assert_eq!(out, b"\x1b_Ga=t,f=100,i=5,q=2;\x1b\\");
    }

    #[test]
    fn a_cell_size_of_nothing_is_skipped() {
        assert_eq!(parse_cell_reply(b"\x1b[6;0;8t"), None);
        assert_eq!(parse_cell_reply(b"\x1b[6;16;0t"), None);
        assert_eq!(parse_cell_reply(b"\x1b[6;16;8;2t"), None);
        assert_eq!(
            parse_cell_reply(b"\x1b[6;0;8t\x1b[6;16;8;2t\x1b[6;16;8t"),
            Some((8, 16))
        );
    }

    #[cfg(unix)]
    #[test]
    fn without_shared_memory_the_graphics_reply_ends_the_wait() {
        // Anything after the replies, a key press say, is left for the key
        // reader.
        let chunks: [Option<&[u8]>; 2] = [Some(b"\x1b_Gi=31;OK\x1b\\\x1b[?62c"), Some(b"x")];
        let mut waits = Vec::new();
        let reply = exchange(
            &mut Vec::new(),
            scripted(&chunks, &mut waits),
            LONG_GRACE,
            LONG_GRACE,
            LONG_GRACE,
            None,
        );
        assert_eq!(reply, chunks[0].unwrap());
        assert_eq!(waits.len(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn readable_says_whether_input_is_waiting() {
        let empty = Pipe::new(b"", false);
        assert!(!readable(empty.read, Duration::ZERO).unwrap());
        let full = Pipe::new(b"x", false);
        assert!(readable(full.read, Duration::ZERO).unwrap());
        let err = readable(-1, Duration::ZERO).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }

    /// `fd` duplicated onto a descriptor too high for select, raising the
    /// limit on open files if need be, or `None` if it cannot be.
    #[cfg(unix)]
    fn high_fd(fd: libc::c_int) -> Option<libc::c_int> {
        let high = libc::FD_SETSIZE as libc::c_int + 11;
        // SAFETY: a zeroed rlimit is valid; getrlimit and setrlimit only
        // read and write it.
        unsafe {
            let mut limit: libc::rlimit = std::mem::zeroed();
            libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit);
            if limit.rlim_cur <= high as libc::rlim_t {
                limit.rlim_cur = limit.rlim_max.min(high as libc::rlim_t + 1);
                libc::setrlimit(libc::RLIMIT_NOFILE, &limit);
            }
        }
        // SAFETY: duplicates an open descriptor onto the lowest free number
        // at or above FD_SETSIZE, so it never takes one another test uses.
        let dup = unsafe { libc::fcntl(fd, libc::F_DUPFD, libc::FD_SETSIZE as libc::c_int) };
        (dup >= libc::FD_SETSIZE as libc::c_int).then_some(dup)
    }

    #[cfg(unix)]
    #[test]
    fn readable_says_whether_input_is_waiting_too_high_for_select() {
        for (input, waiting) in [(&b""[..], false), (&b"x"[..], true)] {
            let pipe = Pipe::new(input, false);
            let Some(high) = high_fd(pipe.read) else {
                return; // The limit cannot be raised here.
            };
            let ready = readable(high, Duration::ZERO);
            // SAFETY: high was opened just above and is closed once.
            unsafe { libc::close(high) };
            assert_eq!(ready.unwrap(), waiting);
        }
    }

    #[cfg(unix)]
    #[test]
    fn read_chunk_gives_up_at_once_on_a_bad_descriptor() {
        let start = Instant::now();
        assert_eq!(read_chunk(-1, Duration::from_secs(5)), None);
        assert!(start.elapsed() < Duration::from_secs(2));
    }

    /// Set errno, as a system call that failed would.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn set_errno(code: libc::c_int) {
        // SAFETY: errno is this thread's own.
        unsafe {
            #[cfg(target_os = "linux")]
            let errno = libc::__errno_location();
            #[cfg(target_os = "macos")]
            let errno = libc::__error();
            *errno = code;
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn interrupted_reads_the_last_error() {
        set_errno(libc::EINTR);
        assert!(interrupted());
        set_errno(libc::EAGAIN);
        assert!(!interrupted());
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn read_chunk_ends_with_the_input_after_an_earlier_signal() {
        // A read that returns nothing has ended, whatever errno an earlier
        // call left behind.
        let pipe = Pipe::new(b"", true);
        set_errno(libc::EINTR);
        assert_eq!(read_chunk(pipe.read, REPLY_TIMEOUT), None);
    }

    #[test]
    fn fuzz_replies() {
        const PARTS: &[&[u8]] = &[
            b"\x1b[?62;4c",
            b"\x1b[?",
            b"c",
            b"\x1b_Gi=31;OK\x1b\\",
            b"\x1b_G",
            b"i=31",
            b"i=32",
            b";",
            b",",
            b"OK",
            b"\x1b",
            b"\\",
            b"\x1b[6;34;17t",
            b"\x1b[6;34;0t",
            b"\x1b[6;0;17t",
            b"\x1b[6;",
            b"t",
            b"65535",
            b"65536",
            b"0",
            b"+1",
            b"99999999999999999999",
            b"\x1b[1;1R",
            b"\x1b[1;3R",
            b"\x1b[1;5R",
            b"\x1b[1;4294967295R",
            b"R",
            b"\xff\xfe",
            "日".as_bytes(),
            b"\x1b]11;rgb:1e1e/1e1e/2e2e\x1b\\",
            b"\x1b]11;rgba:",
            b"rgb:",
            b"/",
            b"ffff",
            b"+fff",
            b"\x07",
        ];
        let reply = |rng: &mut fuzz::Rng| {
            let parts: Vec<&[u8]> = (0..rng.below(12)).map(|_| rng.pick(PARTS)).collect();
            let mut data = parts.concat();
            fuzz::damage_bytes(rng, &mut data, 2);
            data
        };
        fuzz::run(3000, reply, |_, data| {
            has_da1_reply(data);
            parse_graphics_reply(data);
            parse_shm_reply(data);
            parse_text_sizing_reply(data);
            if let Some((w, h)) = parse_cell_reply(data) {
                assert!(w > 0 && h > 0, "a cell with no size");
            }
            let theme = crate::theme::parse_background_reply(data);
            let colour = crate::theme::parse_background_colour(data);
            assert_eq!(theme.is_some(), colour.is_some());
        });
    }
}
