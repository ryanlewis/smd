//! Images in the text flow.
//!
//! A block that is drawn as an image names it with a [`Key`]. The store makes
//! each image once, off the main thread, and the layout reserves rows for it
//! once it is ready. The first time an image is laid out it is uploaded to the
//! terminal; after that only its placement changes, on resize. An image no
//! longer in the document is deleted from the terminal.
//!
//! Until an image is ready, or if making it fails, its block shows as text.
//! A store made with [`Images::text`], for a terminal without kitty graphics,
//! makes no images at all and sends the terminal nothing.
//!
//! A job that panics fails like any other, with a short error. Its thread is
//! named [`JOB_THREAD`] so a panic hook can tell its panics from the app's.

use std::any::Any;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::hash::{BuildHasher, RandomState};
use std::io::{self, Write};
use std::panic::{self, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant, SystemTime};

use resvg::usvg::fontdb::Database;

use crate::doc::{Block, BlockKind, FigureKind};
use crate::theme;
use crate::{kitty, maths, mermaid, raster, remote, svg};

/// How long a shared memory object sent to the terminal is left for it to
/// read. The terminal reads it as soon as it gets the command and removes it;
/// one still there after this was never read and is removed here.
const SHARED_MEMORY_KEEP: Duration = Duration::from_secs(10);

/// What an image is made from. Two blocks with the same key share one image.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Key(pub(crate) String);

/// PNG bytes and the pixel size from their header.
#[derive(Debug, Clone, PartialEq)]
pub struct Png {
    data: Vec<u8>,
    width: u32,
    height: u32,
    /// The file it was read from, unless that was still being written.
    stamp: Option<Stamp>,
}

/// When a file was last changed and its size, to tell whether it changed.
type Stamp = (Option<SystemTime>, u64);

impl Png {
    /// Check that `data` is a PNG and read its size.
    pub fn new(data: Vec<u8>) -> Result<Png, String> {
        const SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";
        if data.len() < 24 || !data.starts_with(SIGNATURE) || &data[12..16] != b"IHDR" {
            return Err("not a PNG".into());
        }
        let be =
            |at: usize| u32::from_be_bytes([data[at], data[at + 1], data[at + 2], data[at + 3]]);
        let (width, height) = (be(16), be(20));
        if width == 0 || height == 0 {
            return Err("PNG has no pixels".into());
        }
        Ok(Png {
            data,
            width,
            height,
            stamp: None,
        })
    }

    /// How many pixels it has.
    pub fn pixels(&self) -> u64 {
        u64::from(self.width) * u64::from(self.height)
    }
}

/// Makes an image. It runs on its own thread.
pub type Job = Box<dyn FnOnce() -> Result<Png, String> + Send>;

/// The name of the threads jobs run on.
pub const JOB_THREAD: &str = "smd-image";

thread_local! {
    /// On a thread running a job, gone once its image is no longer wanted.
    static WANTED: RefCell<Option<Weak<()>>> = const { RefCell::new(None) };
}

/// False on a thread whose image has left the document.
pub fn still_wanted() -> bool {
    WANTED.with_borrow(|wanted| wanted.as_ref().is_none_or(|w| w.strong_count() > 0))
}

/// True on a thread running a job.
pub fn in_job() -> bool {
    std::thread::current().name() == Some(JOB_THREAD)
}

/// Run `job`, turning a panic into a short error.
fn run(job: Job) -> Result<Png, String> {
    panic::catch_unwind(AssertUnwindSafe(job)).unwrap_or_else(|payload| Err(panicked(&*payload)))
}

fn panicked(payload: &(dyn Any + Send)) -> String {
    let message = match payload.downcast_ref::<&str>() {
        Some(message) => message,
        None => payload.downcast_ref::<String>().map_or("", String::as_str),
    };
    match message.lines().next() {
        Some(line) if !line.is_empty() => format!("crashed: {line}"),
        _ => "crashed".into(),
    }
}

/// The ids of the images in the terminal and the names of the shared memory
/// objects sent to it, shared so a panic hook can delete and remove them when
/// the app cannot.
#[derive(Clone, Default)]
pub struct Uploaded {
    ids: Arc<Mutex<HashSet<u32>>>,
    objects: Arc<Mutex<HashSet<String>>>,
}

/// The value behind `mutex`. A panic while the lock was held leaves it as it
/// was.
fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(value) => value,
        Err(poisoned) => poisoned.into_inner(),
    }
}

impl Uploaded {
    /// Remove every shared memory object the terminal may not have read, then
    /// delete every image in the terminal. The objects go first, so they are
    /// removed even when the terminal can no longer be written to.
    pub fn delete_all(&self, out: &mut impl Write) -> io::Result<()> {
        self.remove_objects();
        let ids = lock(&self.ids);
        for &id in ids.iter() {
            kitty::delete(out, id)?;
        }
        out.flush()
    }

    /// Remove every shared memory object the terminal may not have read.
    pub fn remove_objects(&self) {
        for name in lock(&self.objects).drain() {
            kitty::shm::unlink(&name);
        }
    }

    fn set(&self, id: u32, uploaded: bool) {
        let mut ids = lock(&self.ids);
        if uploaded {
            ids.insert(id);
        } else {
            ids.remove(&id);
        }
    }

    /// Note that the object `name` was sent, or that it was removed.
    pub fn set_object(&self, name: &str, sent: bool) {
        let mut objects = lock(&self.objects);
        if sent {
            objects.insert(name.to_string());
        } else {
            objects.remove(name);
        }
    }
}

/// An image that is ready to lay out.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Ready {
    pub id: u32,
    /// Size in pixels.
    pub px: (u32, u32),
}

/// An image laid out `cols` by `rows` cells.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Placement {
    pub id: u32,
    pub cols: u16,
    pub rows: u16,
}

enum State {
    Loading,
    /// The PNG, until it has been uploaded.
    Ready {
        png: Option<Vec<u8>>,
        px: (u32, u32),
        stamp: Option<Stamp>,
    },
    /// Making it failed, for this reason.
    Failed(String),
}

struct Entry {
    id: u32,
    state: State,
    /// The size the terminal has the image placed at. Set once it has been
    /// uploaded, which happens just before it is first placed.
    placed: Option<(u16, u16)>,
    /// Whether a thread is making the image or looking at its file.
    busy: bool,
    /// Tells its threads, by going away with it, that it is not wanted.
    wanted: Arc<()>,
    /// The files to look at once that thread is done.
    next: Option<Vec<PathBuf>>,
}

/// What a thread sends back for the entry with this key and id: its image,
/// or `None` to keep the one it has.
type Sent = (Key, u32, Result<Option<Png>, String>);

pub struct Images {
    /// Cell size in pixels, width then height.
    cell: (u16, u16),
    /// False when the terminal has no kitty graphics: every block is text.
    graphics: bool,
    entries: HashMap<Key, Entry>,
    /// The images the last layout asked for, which [`Images::want`] keeps.
    laid_out: HashSet<Key>,
    /// The directory of the note on screen, which the keys of its images
    /// are relative to.
    base: PathBuf,
    next_id: u32,
    /// Uploaded images that left the document, to delete on the next flush.
    deleted: Vec<u32>,
    uploaded: Uploaded,
    /// Send image data through shared memory rather than as base64.
    shared_memory: bool,
    /// Shared memory objects sent to the terminal, and when.
    objects: Vec<(String, Instant)>,
    tx: Sender<Sent>,
    rx: Receiver<Sent>,
}

impl Entry {
    fn failed(&self) -> bool {
        matches!(self.state, State::Failed(_))
    }
}

/// The id `next`, moving it on to the one after.
fn new_id(next: &mut u32) -> u32 {
    let id = *next;
    *next = id % kitty::MAX_ID + 1;
    id
}

impl Images {
    pub fn new(cell: (u16, u16)) -> Self {
        let (tx, rx) = channel();
        Images {
            cell: (cell.0.max(1), cell.1.max(1)),
            graphics: true,
            entries: HashMap::new(),
            laid_out: HashSet::new(),
            base: PathBuf::new(),
            // Start at a random id, so another program's images in the same
            // terminal, or another smd's, are unlikely to share one.
            next_id: (RandomState::new().hash_one(std::process::id()) % u64::from(kitty::MAX_ID))
                as u32
                + 1,
            deleted: Vec::new(),
            uploaded: Uploaded::default(),
            shared_memory: false,
            objects: Vec::new(),
            tx,
            rx,
        }
    }

    /// A store that never makes an image, for text mode.
    pub fn text() -> Self {
        Images {
            graphics: false,
            ..Images::new((1, 1))
        }
    }

    pub fn cell(&self) -> (u16, u16) {
        self.cell
    }

    pub fn graphics(&self) -> bool {
        self.graphics
    }

    /// Send image data through shared memory, which the terminal said it
    /// can read. Without it, or when an object cannot be made, the data goes
    /// as base64.
    pub fn use_shared_memory(&mut self, on: bool) {
        self.shared_memory = on;
    }

    /// The images this store has in the terminal.
    pub fn uploaded(&self) -> Uploaded {
        self.uploaded.clone()
    }

    /// Take the keys of image files from now on as relative to `base`.
    pub fn set_base(&mut self, base: &Path) {
        self.base = base.to_path_buf();
    }

    /// `key` with an image file's path taken from the note's directory, so
    /// two notes' files of the same name are told apart.
    fn resolved(&self, key: &Key) -> Key {
        match key.0.strip_prefix("file:") {
            Some(src) => path_key(&self.base, src),
            None => key.clone(),
        }
    }

    /// Ask for the image `key`, made by `job` unless it is already known.
    pub fn request(&mut self, key: Key, job: Job) {
        let key = self.resolved(&key);
        if !self.graphics || self.entries.contains_key(&key) {
            return;
        }
        let id = new_id(&mut self.next_id);
        let wanted = Arc::new(());
        let state = match self.start(key.clone(), id, &wanted, || run(job).map(Some)) {
            Ok(()) => State::Loading,
            Err(e) => State::Failed(e.to_string()),
        };
        self.entries.insert(
            key,
            Entry {
                id,
                busy: matches!(state, State::Loading),
                wanted,
                state,
                placed: None,
                next: None,
            },
        );
    }

    /// Do `work` on its own thread, for the entry `key` with this id, which
    /// is `wanted`.
    fn start<F>(&self, key: Key, id: u32, wanted: &Arc<()>, work: F) -> io::Result<()>
    where
        F: FnOnce() -> Result<Option<Png>, String> + Send + 'static,
    {
        let tx = self.tx.clone();
        let wanted = Arc::downgrade(wanted);
        let thread = std::thread::Builder::new().name(JOB_THREAD.into());
        thread.spawn(move || {
            WANTED.set(Some(wanted));
            let _ = tx.send((key, id, work()));
        })?;
        Ok(())
    }

    /// Look again at the file of each image in `blocks`, for one that
    /// changed. The old image stays until the new one is ready. One that
    /// failed is left for [`Images::want`] to try again.
    pub fn look_again(&mut self, blocks: &[Block], base: &Path) {
        let mut files = HashMap::new();
        each_block(blocks, &mut |block| match &block.kind {
            BlockKind::Image { src, .. } if is_local(src) => {
                files.insert(path_key(base, src), paths(base, src));
            }
            _ => {}
        });
        for (key, paths) in files {
            if self.entries.get(&key).is_some_and(|e| !e.failed()) {
                self.look(key, paths);
            }
        }
    }

    /// Look at `paths` for the image `key`, now or once its thread is done.
    fn look(&mut self, key: Key, paths: Vec<PathBuf>) {
        let Some(entry) = self.entries.get_mut(&key) else {
            return;
        };
        if entry.busy {
            entry.next = Some(paths);
            return;
        }
        let shown = match entry.state {
            State::Ready { stamp, .. } => stamp,
            _ => None,
        };
        let (id, wanted) = (entry.id, entry.wanted.clone());
        let started = self.start(key.clone(), id, &wanted, move || changed(paths, shown));
        if let Some(entry) = self.entries.get_mut(&key) {
            entry.busy = started.is_ok();
        }
    }

    /// Ask for exactly these images: start the new ones, try again the ones
    /// that failed, and forget the rest, deleting from the terminal any that
    /// were uploaded.
    pub fn want(&mut self, wanted: Vec<(Key, Job)>) {
        let wanted: Vec<_> = wanted
            .into_iter()
            .map(|(key, job)| (self.resolved(&key), job))
            .collect();
        let keep: HashSet<&Key> = wanted.iter().map(|(k, _)| k).collect();
        let laid_out = &self.laid_out;
        let deleted = &mut self.deleted;
        self.entries.retain(|key, entry| {
            if laid_out.contains(key) {
                return true;
            }
            if entry.failed() {
                return false;
            }
            let kept = keep.contains(key);
            if !kept && entry.placed.is_some() {
                deleted.push(entry.id);
            }
            kept
        });
        for (key, job) in wanted {
            self.request(key, job);
        }
    }

    /// Ask for exactly these images for the layout, as the headings it drew
    /// at its width: start the new ones and forget the ones the last layout
    /// asked for and this one did not, deleting from the terminal any that
    /// were uploaded. One that failed is not tried again, as layouts follow
    /// one another without the image changing.
    pub fn want_laid_out(&mut self, wanted: Vec<(Key, Job)>) {
        let keep: HashSet<Key> = wanted.iter().map(|(k, _)| k.clone()).collect();
        let old = std::mem::take(&mut self.laid_out);
        let deleted = &mut self.deleted;
        self.entries.retain(|key, entry| {
            let kept = !old.contains(key) || keep.contains(key);
            if !kept && entry.placed.is_some() {
                deleted.push(entry.id);
            }
            kept
        });
        for (key, job) in wanted {
            self.request(key, job);
        }
        self.laid_out = keep;
    }

    /// Take in the images that finished since the last call. Returns true when
    /// any did, so the layout must be redone.
    pub fn receive(&mut self) -> bool {
        let mut changed = false;
        while let Ok((key, id, result)) = self.rx.try_recv() {
            // Results for images that left the document are dropped.
            let Some(entry) = self.entries.get_mut(&key).filter(|e| e.id == id) else {
                continue;
            };
            entry.busy = false;
            let next = entry.next.take();
            let state = match result {
                Ok(Some(png)) => Some(State::Ready {
                    px: (png.width, png.height),
                    png: Some(png.data),
                    stamp: png.stamp,
                }),
                Ok(None) => None,
                Err(e) => Some(State::Failed(e)),
            };
            if let Some(state) = state {
                // The terminal has the old one under its id.
                if entry.placed.take().is_some() {
                    self.deleted.push(id);
                    entry.id = new_id(&mut self.next_id);
                }
                entry.state = state;
                changed = true;
            }
            if let Some(paths) = next {
                self.look(key, paths);
            }
        }
        changed
    }

    /// The image `key`, if it is ready to lay out.
    pub fn ready(&self, key: &Key) -> Option<Ready> {
        match self.entries.get(&self.resolved(key))? {
            Entry {
                id,
                state: State::Ready { px, .. },
                ..
            } => Some(Ready { id: *id, px: *px }),
            _ => None,
        }
    }

    /// Why making the image `key` failed, if it did.
    pub fn error(&self, key: &Key) -> Option<&str> {
        match &self.entries.get(&self.resolved(key))?.state {
            State::Failed(e) => Some(e),
            _ => None,
        }
    }

    /// Bring the terminal in line with a layout: delete images that left the
    /// document, upload images laid out for the first time and place images
    /// whose size changed. Nothing is sent for an image already placed at its
    /// size, so redraws send no image commands at all. Returns whether
    /// anything was sent.
    pub fn flush(&mut self, out: &mut impl Write, placements: &[Placement]) -> io::Result<bool> {
        let mut sent = false;
        for id in self.deleted.drain(..) {
            kitty::delete(out, id)?;
            self.uploaded.set(id, false);
            sent = true;
        }
        for p in placements {
            let Some(entry) = self.entries.values_mut().find(|e| e.id == p.id) else {
                continue;
            };
            let State::Ready { png, .. } = &mut entry.state else {
                continue;
            };
            if let Some(data) = png.take() {
                self.uploaded.set(entry.id, true);
                let object = self.shared_memory.then(|| kitty::shm::create(&data).ok());
                match object.flatten() {
                    Some(name) => {
                        // Tracked first, so it is removed even if the write fails.
                        self.objects.push((name.clone(), Instant::now()));
                        self.uploaded.set_object(&name, true);
                        kitty::upload_shared(out, entry.id, &name, data.len())?;
                    }
                    None => kitty::upload(out, entry.id, &data)?,
                }
                sent = true;
            }
            if entry.placed != Some((p.cols, p.rows)) {
                kitty::place(out, entry.id, p.cols, p.rows)?;
                entry.placed = Some((p.cols, p.rows));
                sent = true;
            }
        }
        if sent {
            out.flush()?;
        }
        self.unlink_objects(Instant::now(), SHARED_MEMORY_KEEP);
        Ok(sent)
    }

    /// Remove the shared memory objects sent `keep` or longer before `now`.
    /// Most are gone already: the terminal removes each it reads.
    fn unlink_objects(&mut self, now: Instant, keep: Duration) {
        let uploaded = &self.uploaded;
        self.objects.retain(|(name, sent)| {
            let keep = now.saturating_duration_since(*sent) < keep;
            if !keep {
                kitty::shm::unlink(name);
                uploaded.set_object(name, false);
            }
            keep
        });
    }

    /// Delete every uploaded image from the terminal, as on exit.
    pub fn delete_all(&mut self, out: &mut impl Write) -> io::Result<()> {
        self.want_laid_out(Vec::new());
        self.want(Vec::new());
        let flushed = self.flush(out, &[]);
        self.unlink_objects(Instant::now(), Duration::ZERO);
        flushed.map(|_| ())
    }
}

/// The image a block is drawn as, if any. An image file's key is relative to
/// the note on screen. A heading's image depends on the width it is laid out
/// in, so the layout asks for it (see [`Images::want_laid_out`]).
pub fn key(block: &Block) -> Option<Key> {
    match &block.kind {
        BlockKind::Image { src, .. } => image_key(src, remote::enabled()),
        BlockKind::Figure {
            kind: FigureKind::Math,
            source,
        } => Some(Key(format!("math:{}:{source}", maths::dark_background()))),
        BlockKind::Figure {
            kind: FigureKind::Mermaid,
            source,
        } => Some(Key(format!(
            "mermaid:{}",
            mermaid::name(source, theme::current())
        ))),
        _ => None,
    }
}

/// The key of the image at `src`: a local file, or a web image when `remote`
/// is on. Other images are left as text.
fn image_key(src: &str, remote: bool) -> Option<Key> {
    if is_local(src) {
        Some(Key(format!("file:{src}")))
    } else if remote && remote::is_remote(src) {
        Some(Key(format!("url:{src}")))
    } else {
        None
    }
}

/// The image a block is drawn as and how to make it. Relative paths are taken
/// from `base`, the directory of the markdown file.
pub fn wanted(block: &Block, base: &Path) -> Option<(Key, Job)> {
    let mut key = key(block)?;
    let job: Job = match &block.kind {
        BlockKind::Image { src, .. } if key.0.starts_with("url:") => remote::job(src.clone()),
        BlockKind::Image { src, .. } => {
            key = path_key(base, src);
            let paths = paths(base, src);
            Box::new(move || load(there(&paths)))
        }
        BlockKind::Figure {
            kind: FigureKind::Math,
            source,
        } => {
            let (source, dark) = (source.clone(), maths::dark_background());
            Box::new(move || maths::render(&source, dark))
        }
        BlockKind::Figure {
            kind: FigureKind::Mermaid,
            source,
        } => mermaid::job(source.clone(), theme::current()),
        _ => return None,
    };
    Some((key, job))
}

/// The key of the image file `src` in the directory `base`.
fn path_key(base: &Path, src: &str) -> Key {
    Key(format!("path:{}", base.join(src).display()))
}

/// The files the image `src` of a note in `base` may be, in the order to look
/// for them.
fn paths(base: &Path, src: &str) -> Vec<PathBuf> {
    candidates(src).map(|src| base.join(src)).collect()
}

/// The first of `paths` that is there, or the path as written for the error.
fn there(paths: &[PathBuf]) -> &Path {
    paths.iter().find(|p| p.is_file()).unwrap_or(&paths[0])
}

fn stamp(path: &Path) -> Option<Stamp> {
    let file = path.metadata().ok()?;
    Some((file.modified().ok(), file.len()))
}

/// Whether `data` has its end if it is a PNG or a JPEG, which may load
/// without it. Other files fail to.
fn whole(data: &[u8]) -> bool {
    let last = |mark: &[u8]| data.windows(mark.len()).rposition(|w| w == mark);
    if data.starts_with(b"\x89PNG") {
        last(b"IEND\xaeB`\x82").is_some()
    } else if data.starts_with(b"\xff\xd8") {
        // A thumbnail in it, which comes before its own pixels, has an end too.
        last(b"\xff\xd9") > last(b"\xff\xda")
    } else {
        true
    }
}

/// The image in the first of `paths` that is there, unless it is the one
/// `shown`, cannot be read or is still being written. Fails when none is
/// there, or it is an SVG that is given up on.
fn changed(paths: Vec<PathBuf>, shown: Option<Stamp>) -> Result<Option<Png>, String> {
    let path = there(&paths).to_path_buf();
    if shown.is_some() && stamp(&path) == shown {
        return Ok(None);
    }
    let file = path.clone();
    match run(Box::new(move || load(&file))) {
        Ok(png) => Ok(png.stamp.is_some().then_some(png)),
        Err(e) if e == svg::GIVEN_UP => Err(e),
        Err(e) => match path.metadata() {
            Err(gone) if gone.kind() == io::ErrorKind::NotFound => Err(e),
            _ => Ok(None),
        },
    }
}

/// Every image the blocks, and the blocks inside them, are drawn as.
pub fn wanted_in(blocks: &[Block], base: &Path, out: &mut Vec<(Key, Job)>) {
    each_block(blocks, &mut |block| out.extend(wanted(block, base)));
}

/// Call `f` on each of the blocks, and on the blocks inside them.
fn each_block(blocks: &[Block], f: &mut impl FnMut(&Block)) {
    for block in blocks {
        f(block);
        match &block.kind {
            BlockKind::Quote(inner)
            | BlockKind::Callout { blocks: inner, .. }
            | BlockKind::Details { blocks: inner, .. } => each_block(inner, f),
            BlockKind::Embed { doc, .. } => each_block(&doc.blocks, f),
            BlockKind::List { items, .. } => {
                for item in items {
                    each_block(&item.blocks, f);
                }
            }
            BlockKind::Definition { definitions, .. } => {
                for details in definitions {
                    each_block(details, f);
                }
            }
            _ => {}
        }
    }
}

/// The files `src` may mean, in the order to look for them: as written,
/// then decoded, as editors write spaces in paths as %20; then the same
/// without a `#fragment` and then also without a `?query`, which links meant
/// for a web page carry, such as `logo.png#gh-dark-mode-only`.
fn candidates(src: &str) -> impl Iterator<Item = String> {
    let unfragmented = src.split_once('#').map(|(path, _)| path);
    let unqueried = unfragmented
        .unwrap_or(src)
        .split_once('?')
        .map(|(path, _)| path);
    let written = [Some(src), unfragmented, unqueried].into_iter().flatten();
    written.flat_map(|src| {
        [Some(src.to_string()), percent_decode(src)]
            .into_iter()
            .flatten()
    })
}

/// Images on the web are not files.
pub(crate) fn is_local(src: &str) -> bool {
    !src.is_empty() && !src.contains("://") && !src.starts_with("data:")
}

/// `src` with its %XX escapes decoded, if it has any.
fn percent_decode(src: &str) -> Option<String> {
    if !src.contains('%') {
        return None;
    }
    let bytes = src.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = bytes
            .get(i + 1..i + 3)
            .and_then(|h| std::str::from_utf8(h).ok())
            .and_then(|h| u8::from_str_radix(h, 16).ok());
        match (bytes[i], hex) {
            (b'%', Some(byte)) => {
                out.push(byte);
                i += 3;
            }
            (byte, _) => {
                out.push(byte);
                i += 1;
            }
        }
    }
    String::from_utf8(out).ok()
}

/// A PNG, GIF or JPEG file, told apart by its first bytes, or an SVG, told
/// by its name. A GIF shows its first frame.
fn load(path: &Path) -> Result<Png, String> {
    let before = stamp(path);
    let data = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let written = whole(&data) && stamp(path) == before;
    let mut png = if svg::is_svg(path) {
        svg(&data, Hrefs::Beside(path.parent()))?
    } else {
        raster_image(data)?
    };
    png.stamp = before.filter(|_| written);
    Ok(png)
}

/// A GIF, JPEG or PNG, told apart by their first bytes.
fn raster_image(data: Vec<u8>) -> Result<Png, String> {
    if data.starts_with(b"GIF8") {
        gif(&data)
    } else if data.starts_with(b"\xff\xd8\xff") {
        jpeg(&data, usize::MAX)
    } else {
        Png::new(data)
    }
}

/// An image from the web, told apart by its bytes, as servers often give
/// the wrong type and URLs often have no extension. An SVG may only use
/// images inside itself, never files or other URLs.
pub fn decode_remote(data: Vec<u8>) -> Result<Png, String> {
    let raster = [b"GIF8".as_slice(), b"\xff\xd8\xff", b"\x89PNG"];
    if raster.iter().any(|magic| data.starts_with(magic)) {
        if data.starts_with(b"\xff\xd8\xff") {
            return jpeg(&data, MAX_PIXELS);
        }
        raster_image(data)
    } else if data.starts_with(b"\x1f\x8b") {
        // usvg would unzip an SVGZ with no limit on its size.
        Err("gzipped images from the web are not shown".into())
    } else if looks_like_svg(&data) {
        svg(&data, Hrefs::Embedded)
    } else {
        raster_image(data)
    }
}

/// Whether `data` is an SVG: an `<svg` tag, past any XML declaration,
/// comments or doctype, however long. Raster images are told apart first.
fn looks_like_svg(data: &[u8]) -> bool {
    data.windows(4).any(|w| w == b"<svg")
}

/// The images an SVG may draw.
#[derive(Clone, Copy)]
enum Hrefs<'a> {
    /// Files beside it, in this directory, and `data:` URLs.
    Beside(Option<&'a Path>),
    /// Only `data:` URLs.
    Embedded,
}

/// The most pixels an SVG, an image from the web or a GIF's screen may have.
pub const MAX_PIXELS: usize = 40_000_000;

/// A GIF's first frame, placed on its logical screen, which grows to hold the
/// frame if it is too small. What the frame does not cover, and its
/// transparent pixels, stay transparent.
fn gif(data: &[u8]) -> Result<Png, String> {
    let error = |e: gif::DecodingError| format!("GIF: {e}");
    let mut options = gif::DecodeOptions::new();
    options.set_color_output(gif::ColorOutput::RGBA);
    let mut decoder = options.read_info(data).map_err(error)?;
    let screen = (usize::from(decoder.width()), usize::from(decoder.height()));
    let frame = decoder
        .read_next_frame()
        .map_err(error)?
        .ok_or("GIF has no frames")?;
    let (left, top) = (usize::from(frame.left), usize::from(frame.top));
    let frame_width = usize::from(frame.width);
    let width = screen.0.max(left + frame_width);
    let height = screen.1.max(top + usize::from(frame.height));
    if width * height > MAX_PIXELS {
        return Err("GIF too large".into());
    }
    let mut pixels = vec![0u8; width * height * 4];
    let n = frame_width * 4;
    for y in 0..usize::from(frame.height) {
        let at = ((top + y) * width + left) * 4;
        pixels[at..at + n].copy_from_slice(&frame.buffer[y * n..(y + 1) * n]);
    }
    let data = raster::encode(width as u32, height as u32, png::ColorType::Rgba, &pixels)?;
    Png::new(data)
}

/// Pixels per SVG user unit (a CSS pixel), as on a high-density screen, as
/// diagrams are drawn.
const SVG_SCALE: f32 = 2.0;

/// Gives a file an SVG names, if it may draw it.
pub type Files<'a> = dyn Fn(&str) -> Option<Arc<Vec<u8>>> + Send + Sync + 'a;

/// The PNG of an SVG, drawn at [`SVG_SCALE`], or smaller to keep within
/// [`MAX_PIXELS`], and then divided by `shrink`. The images it names come from `files`; with none, it may
/// use only those inside itself. Text is set in the fonts mermaid labels use.
pub fn draw_svg(data: &[u8], files: Option<&Files>, shrink: f32) -> Result<Vec<u8>, String> {
    let unzipped;
    let data = if data.starts_with(b"\x1f\x8b") {
        unzipped = resvg::usvg::decompress_svgz(data).map_err(|e| format!("SVG: {e}"))?;
        &unzipped
    } else {
        data
    };
    let text = std::str::from_utf8(data).map_err(|e| format!("SVG: {e}"))?;
    let text = css_fallbacks(text);
    let mut options = resvg::usvg::Options {
        fontdb: svg_fonts().clone(),
        ..Default::default()
    };
    let resolver = &mut options.image_href_resolver;
    if let Some(files) = files {
        resolver.resolve_string = Box::new(move |href, options| {
            let data = files(href)?;
            // `text/plain` is told by its bytes.
            let mime = if svg::is_svg(Path::new(href)) {
                "image/svg+xml"
            } else {
                "text/plain"
            };
            (options.image_href_resolver.resolve_data)(mime, data, options)
        });
    } else {
        // usvg reads any other href as a file path; refuse them all.
        resolver.resolve_string = Box::new(|_, _| None);
        resolver.resolve_data = Box::new(|mime, data, _| web_data(mime, data));
    }
    let tree = resvg::usvg::Tree::from_str(&text, &options).map_err(|e| format!("SVG: {e}"))?;
    let (scale, width, height) = svg_size(tree.size().width(), tree.size().height(), shrink);
    let mut pixmap = resvg::tiny_skia::Pixmap::new(width, height).ok_or("SVG has no size")?;
    let transform = resvg::tiny_skia::Transform::from_scale(scale, scale);
    resvg::render(&tree, transform, &mut pixmap.as_mut());
    let pixels: Vec<u8> = pixmap
        .pixels()
        .iter()
        .flat_map(|p| {
            let c = p.demultiply();
            [c.red(), c.green(), c.blue(), c.alpha()]
        })
        .collect();
    raster::encode(width, height, png::ColorType::Rgba, &pixels)
}

/// The scale [`draw_svg`] draws an SVG of `w` by `h` at, and the width and
/// height it then has in pixels.
fn svg_size(w: f32, h: f32, shrink: f32) -> (f32, u32, u32) {
    let most = (MAX_PIXELS as f32 / (w * h)).sqrt();
    let scale = SVG_SCALE.min(most) / shrink;
    // Rounded down, so a shrunk SVG stays within the limit.
    (scale, (w * scale) as u32, (h * scale) as u32)
}

/// An SVG, drawn by [`svg::draw`] in its own process.
fn svg(data: &[u8], hrefs: Hrefs) -> Result<Png, String> {
    let dir = match hrefs {
        Hrefs::Beside(dir) => dir.map(Path::to_path_buf),
        Hrefs::Embedded => None,
    };
    svg::draw(data.to_vec(), dir)
}

/// A `data:` image inside an SVG from the web: a PNG, JPEG, GIF or WebP no
/// larger than [`MAX_PIXELS`], as its header says. Not an SVG, as usvg
/// would unzip a gzipped one with no limit on its size.
fn web_data(mime: &str, data: Arc<Vec<u8>>) -> Option<resvg::usvg::ImageKind> {
    use resvg::usvg::ImageKind;
    // A JPEG is measured by the decoder that draws it, as imagesize can be
    // shown a different size.
    let (width, height) = match mime {
        "image/jpg" | "image/jpeg" => jpeg_size(&data).ok()?,
        _ => imagesize::blob_size(&data)
            .map(|size| (size.width, size.height))
            .ok()?,
    };
    if width.saturating_mul(height) > MAX_PIXELS {
        return None;
    }
    match mime {
        "image/png" => Some(ImageKind::PNG(data)),
        "image/jpg" | "image/jpeg" => Some(ImageKind::JPEG(data)),
        "image/gif" => Some(ImageKind::GIF(data)),
        "image/webp" => Some(ImageKind::WEBP(data)),
        _ => None,
    }
}

/// `text` with each CSS `var(--name, fallback)` replaced by its fallback.
/// SVGs made for web pages colour themselves this way, and resvg does not
/// read `var()`. One with no fallback is left alone. This takes time in line
/// with the length of `text` and does not recurse, as an SVG from the web
/// may nest them as deep as it likes.
fn css_fallbacks(text: &str) -> String {
    let closing = var_closing_brackets(text);
    let mut out = String::with_capacity(text.len());
    // The fallbacks being copied into this one: where each ends, and where
    // to go on from after it.
    let mut outer = Vec::new();
    let (mut at, mut end) = (0, text.len());
    loop {
        let Some(found) = text[at..end].find("var(") else {
            out.push_str(&text[at..end]);
            let Some((outer_end, next)) = outer.pop() else {
                return out;
            };
            (at, end) = (next, outer_end);
            continue;
        };
        let var = at + found;
        out.push_str(&text[at..var]);
        let open = var + 3;
        let Some(&close) = closing.get(&open) else {
            out.push_str("var(");
            at = open + 1;
            continue;
        };
        if let Some(comma) = text[open + 1..close].find(',') {
            // Copy the fallback, trimmed, then go on after the bracket.
            let fallback = text[open + 2 + comma..close].trim_start();
            let from = close - fallback.len();
            outer.push((end, close + 1));
            (at, end) = (from, from + fallback.trim_end().len());
        } else {
            // No fallback here, nor in any `var(` inside it.
            out.push_str(&text[var..=close]);
            at = close + 1;
        }
    }
}

/// The closing bracket of each `var(` in `text` that has one, by the index
/// of its opening bracket, found in one pass.
fn var_closing_brackets(text: &str) -> HashMap<usize, usize> {
    let mut closing = HashMap::new();
    // Each `var(` not yet closed, and how many brackets were open before it.
    let mut open = Vec::new();
    let mut depth = 0;
    for (i, b) in text.bytes().enumerate() {
        match b {
            b'(' => {
                if text.as_bytes()[..i].ends_with(b"var") {
                    open.push((i, depth));
                }
                depth += 1;
            }
            b')' if depth > 0 => {
                depth -= 1;
                if let Some(&(at, before)) = open.last()
                    && before == depth
                {
                    open.pop();
                    closing.insert(at, i);
                }
            }
            _ => {}
        }
    }
    closing
}

/// The fonts SVG text is set in: the proportional ones mermaid labels use,
/// for every family but monospace, and the monospace one code uses. Read
/// once. Named fonts an SVG asks for that are not here fall back to these.
pub fn svg_fonts() -> &'static Arc<Database> {
    static FONTS: OnceLock<Arc<Database>> = OnceLock::new();
    FONTS.get_or_init(|| {
        let mut db = Database::new();
        // fontdb is built without its `fs` feature, so read the file here.
        let load = |db: &mut Database, path: &str| {
            if let Ok(data) = std::fs::read(path) {
                db.load_font_data(data);
            }
        };
        let family = |db: &Database| {
            db.faces()
                .last()
                .and_then(|f| f.families.first())
                .map(|(name, _)| name.clone())
        };
        if let Some((regular, bold)) = raster::sans_files() {
            load(&mut db, regular);
            if let Some(sans) = family(&db) {
                db.set_sans_serif_family(&sans);
                db.set_serif_family(&sans);
                db.set_cursive_family(&sans);
                db.set_fantasy_family(&sans);
            }
            if let Some(bold) = bold {
                load(&mut db, bold);
            }
        }
        if let Some(mono) = raster::mono_file() {
            load(&mut db, mono);
            if let Some(mono) = family(&db) {
                db.set_monospace_family(mono);
            }
        }
        Arc::new(db)
    })
}

/// A JPEG in the colours the decoder gives, upright. It is refused before it
/// is decoded if its header claims more than `max_pixels`, as the decoder
/// makes room for every pixel the header claims.
fn jpeg(data: &[u8], max_pixels: usize) -> Result<Png, String> {
    use zune_jpeg::zune_core::colorspace::ColorSpace;
    let mut decoder = zune_jpeg::JpegDecoder::new(io::Cursor::new(data));
    decoder.decode_headers().map_err(|e| format!("JPEG: {e}"))?;
    let info = decoder.info().ok_or("JPEG has no size")?;
    if usize::from(info.width) * usize::from(info.height) > max_pixels {
        return Err("JPEG too large".into());
    }
    let pixels = decoder.decode().map_err(|e| format!("JPEG: {e}"))?;
    let info = decoder.info().ok_or("JPEG has no size")?;
    let color = match decoder.output_colorspace() {
        Some(ColorSpace::RGB) => png::ColorType::Rgb,
        Some(ColorSpace::RGBA) => png::ColorType::Rgba,
        Some(ColorSpace::Luma) => png::ColorType::Grayscale,
        Some(ColorSpace::LumaA) => png::ColorType::GrayscaleAlpha,
        _ => return Err("JPEG colours not supported".into()),
    };
    let turn = exif(data).and_then(orientation);
    let size = (info.width.into(), info.height.into());
    let (pixels, (width, height)) = upright(pixels, size, color.samples(), turn.unwrap_or(1));
    let data = raster::encode(width as u32, height as u32, color, &pixels)?;
    Png::new(data)
}

/// The first EXIF data in a JPEG. The decoder gives the last, which may be an
/// old copy, or the end of data too long for one segment.
fn exif(jpeg: &[u8]) -> Option<&[u8]> {
    let mut rest = jpeg.get(2..)?;
    // Up to the pixels, each segment is a marker and then its length, which
    // counts itself.
    while let [0xff, marker, after @ ..] = rest
        && *marker != 0xda
    {
        if *marker == 0xff {
            // Any number of these may come before a marker.
            rest = &rest[1..];
            continue;
        }
        let len = usize::from(u16::from_be_bytes(*after.first_chunk()?));
        let segment = after.get(2..len)?;
        if *marker == 0xe1
            && let Some(exif) = segment.strip_prefix(b"Exif\0\0")
            && (exif.starts_with(b"MM\0*") || exif.starts_with(b"II*\0"))
        {
            return Some(exif);
        }
        rest = &after[len..];
    }
    None
}

/// The orientation in a JPEG's EXIF data, from 1 to 8, which says how to turn
/// the picture. `None` when there is none or it makes no sense.
fn orientation(exif: &[u8]) -> Option<u8> {
    let big = exif.starts_with(b"MM");
    let number = |bytes: &[u8]| {
        let add = |n: usize, b: &u8| n << 8 | usize::from(*b);
        if big {
            bytes.iter().fold(0, add)
        } else {
            bytes.iter().rev().fold(0, add)
        }
    };
    // The tags are in a table: how many there are, then 12 bytes for each,
    // which are its name, its type, how many values it has and the value.
    let table = exif.get(number(exif.get(4..8)?)..)?;
    let (count, tags) = table.split_at_checked(2)?;
    let mut tags = tags.as_chunks::<12>().0.iter().take(number(count));
    let tag = tags.find(|tag| number(&tag[..2]) == 0x0112)?;
    let short = number(&tag[2..4]) == 3;
    let value = number(&tag[8..10]);
    (short && (1..=8).contains(&value)).then_some(value as u8)
}

/// The pixels of a picture `width` by `height`, of `samples` bytes each,
/// turned to stand upright from an EXIF `orientation`, and its new size.
fn upright(
    pixels: Vec<u8>,
    (width, height): (usize, usize),
    samples: usize,
    orientation: u8,
) -> (Vec<u8>, (usize, usize)) {
    if orientation == 1 {
        return (pixels, (width, height));
    }
    // Rows and columns change places, and then either may be reversed.
    let swapped = orientation >= 5;
    let from_right = matches!(orientation, 2 | 3 | 7 | 8);
    let from_bottom = matches!(orientation, 3 | 4 | 6 | 7);
    let size = if swapped {
        (height, width)
    } else {
        (width, height)
    };
    let mut out = Vec::with_capacity(pixels.len());
    for y in 0..size.1 {
        for x in 0..size.0 {
            let (x, y) = if swapped { (y, x) } else { (x, y) };
            let x = if from_right { width - 1 - x } else { x };
            let y = if from_bottom { height - 1 - y } else { y };
            let at = (y * width + x) * samples;
            out.extend_from_slice(&pixels[at..at + samples]);
        }
    }
    (out, size)
}

/// A JPEG's width and height, from its header.
fn jpeg_size(data: &[u8]) -> Result<(usize, usize), String> {
    let mut decoder = zune_jpeg::JpegDecoder::new(io::Cursor::new(data));
    decoder.decode_headers().map_err(|e| format!("JPEG: {e}"))?;
    let info = decoder.info().ok_or("JPEG has no size")?;
    Ok((info.width.into(), info.height.into()))
}

/// Cells to show an image of `px` pixels at its natural size, shrunk to at
/// most `max_cols` columns, keeping its shape. A placeholder can address at
/// most [`kitty::MAX_CELLS`] rows and columns.
///
/// Ghostty stretches an image to fill its cells, so a shrunken image takes
/// whole rows first and the columns from them: rounding the rows up would
/// squash it sideways. `None` when it would be less than a row tall.
pub fn fit(px: (u32, u32), cell: (u16, u16), max_cols: u16) -> Option<(u16, u16)> {
    let (cw, ch) = (u64::from(cell.0.max(1)), u64::from(cell.1.max(1)));
    let (w, h) = (u64::from(px.0.max(1)), u64::from(px.1.max(1)));
    let limit = u64::from(kitty::MAX_CELLS);
    let max_cols = u64::from(max_cols).clamp(1, limit);
    let mut cols = w.div_ceil(cw);
    let mut rows = h.div_ceil(ch);
    if cols > max_cols || rows > limit {
        rows = (h * max_cols * cw / (w * ch)).min(rows).min(limit);
        if rows == 0 {
            return None;
        }
        cols = (w * rows * ch).div_ceil(h * cw).clamp(1, max_cols);
    }
    Some((cols as u16, rows as u16))
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::doc::parse;
    use crate::fuzz;
    use crate::raster::Bitmap;
    use crate::testdir::TempDir;
    use std::time::{Duration, Instant};

    /// A PNG header for an image `w` by `h` pixels; enough for `Png::new`.
    pub fn png(w: u32, h: u32) -> Vec<u8> {
        let mut data = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR".to_vec();
        data.extend(w.to_be_bytes());
        data.extend(h.to_be_bytes());
        data.extend([8, 6, 0, 0, 0]);
        data.extend(b"IEND\xaeB`\x82");
        data
    }

    pub fn job(data: Vec<u8>) -> Job {
        Box::new(move || Png::new(data))
    }

    pub fn file_key(src: &str) -> Key {
        Key(format!("file:{src}"))
    }

    /// Wait for the jobs started so far to finish.
    pub fn settle(images: &mut Images) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            images.receive();
            if !images.entries.values().any(|e| e.busy) {
                return;
            }
            assert!(Instant::now() < deadline, "images not ready");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn commands(out: Vec<u8>) -> Vec<String> {
        String::from_utf8(out)
            .unwrap()
            .split("\x1b\\")
            .filter(|c| !c.is_empty())
            .map(|c| c.chars().take_while(|&c| c != ';').collect())
            .collect()
    }

    #[test]
    fn png_size_comes_from_the_header() {
        let png = Png::new(png(1568, 224)).unwrap();
        assert_eq!((png.width, png.height), (1568, 224));
        assert!(Png::new(b"GIF89a".to_vec()).is_err());
        assert!(Png::new(super::tests::png(0, 4)).is_err());
    }

    #[test]
    fn fit_keeps_small_images_at_natural_size() {
        assert_eq!(fit((160, 32), (8, 16), 80), Some((20, 2)));
        // Part cells round up.
        assert_eq!(fit((161, 33), (8, 16), 80), Some((21, 3)));
    }

    #[test]
    fn fit_shrinks_wide_images_to_the_width_keeping_shape() {
        assert_eq!(fit((1600, 320), (8, 16), 100), Some((100, 10)));
        // 2.86 rows at 40 columns: two whole rows, and 28 columns to match.
        assert_eq!(fit((1568, 224), (17, 34), 40), Some((28, 2)));
    }

    /// The shown width over height, against the image's, in cells.
    fn shape_error(px: (u32, u32), cell: (u16, u16), size: (u16, u16)) -> f64 {
        let want = f64::from(px.0) / f64::from(px.1) * f64::from(cell.1) / f64::from(cell.0);
        (f64::from(size.0) - want * f64::from(size.1)).abs()
    }

    #[test]
    fn fit_keeps_a_wide_short_image_in_shape_at_one_to_three_rows() {
        let cell = (10, 20);
        // 134 by 4 cells, like a long heading.
        let px = (1340, 80);
        for (max_cols, want) in [(110, (101, 3)), (84, (67, 2)), (60, (34, 1))] {
            let size = fit(px, cell, max_cols).unwrap();
            assert_eq!(size, want, "in {max_cols} columns");
            assert!(shape_error(px, cell, size) < 1.0, "{size:?}");
        }
        // Less than a row tall in 33 columns.
        assert_eq!(fit(px, cell, 33), None);
        assert_eq!(fit((1000, 10), cell, 0), None);
    }

    #[test]
    fn fit_keeps_every_shrunken_image_in_shape() {
        let cell = (9, 19);
        for w in (50u32..3000).step_by(37) {
            for h in (10..400).step_by(13) {
                // Only shrunken images: at natural size part cells round up.
                for max_cols in [1, 7, 20, 40, 84, 200] {
                    if w.div_ceil(9) <= u32::from(max_cols) {
                        continue;
                    }
                    if let Some(size) = fit((w, h), cell, max_cols) {
                        assert!(size.0 <= max_cols, "{w}x{h} in {max_cols}: {size:?}");
                        assert!(shape_error((w, h), cell, size) < 1.0, "{w}x{h}: {size:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn fit_stays_within_the_placeholder_limit() {
        let (cols, rows) = fit((100, 100_000), (10, 20), 80).unwrap();
        assert_eq!(rows, kitty::MAX_CELLS);
        assert!((1..=80).contains(&cols));
        // As wide as a placeholder allows is still less than a row tall.
        assert_eq!(fit((100_000, 100), (10, 20), 1000), None);
        let (cols, rows) = fit((10_000, 1000), (10, 20), 1000).unwrap();
        assert_eq!((cols, rows), (280, 14));
        assert!(cols <= kitty::MAX_CELLS);
    }

    #[test]
    fn only_local_images_have_a_key() {
        let doc = parse("![a](pics/a.png)\n\n![b](https://x.org/b.png)\n\ntext\n");
        let keys: Vec<Option<Key>> = doc.blocks.iter().map(key).collect();
        assert_eq!(keys, vec![Some(file_key("pics/a.png")), None, None]);
    }

    #[test]
    fn web_images_have_a_key_only_when_turned_on() {
        let url = "https://x.org/b.png";
        assert_eq!(image_key(url, false), None);
        assert_eq!(image_key(url, true), Some(Key(format!("url:{url}"))));
        assert_eq!(
            image_key("HTTP://x.org/b", true),
            Some(Key("url:HTTP://x.org/b".into()))
        );
        // Only http and https are fetched.
        assert_eq!(image_key("ftp://x.org/b.png", true), None);
        assert_eq!(image_key("data:image/png;base64,AA", true), None);
        assert_eq!(image_key("a.png", true), Some(file_key("a.png")));
    }

    #[test]
    fn a_web_image_is_told_by_its_bytes() {
        let red = svg_bytes(5, 3, "<rect width='5' height='3' fill='red'/>");
        let xml = [
            b"<?xml version='1.0'?>\n<!-- made by hand -->\n".to_vec(),
            red.clone(),
        ]
        .concat();
        for data in [red, xml] {
            let png = decode_remote(data).unwrap();
            assert_eq!((png.width, png.height), (10, 6));
        }
        let jpeg = include_bytes!("../tests/fixtures/red-5x3.jpg").to_vec();
        assert_eq!(decode_remote(jpeg).unwrap().width, 5);
        assert_eq!(decode_remote(png(7, 8)).unwrap().width, 7);
        assert!(decode_remote(b"<html>not found</html>".to_vec()).is_err());
    }

    #[test]
    fn a_web_image_with_svg_in_its_metadata_is_not_an_svg() {
        let data = [png(2, 2), b"tEXt<svg xmlns".to_vec()].concat();
        assert_eq!(decode_remote(data).unwrap().width, 2);
    }

    #[test]
    fn a_web_svg_with_a_long_prologue_is_an_svg() {
        let comment = format!("<!-- {} -->\n", "licence text ".repeat(400));
        let data = [comment.into_bytes(), svg_bytes(5, 3, "")].concat();
        assert!(data.len() > 5000);
        assert_eq!(decode_remote(data).unwrap().width, 10);
    }

    #[test]
    fn a_gzipped_web_image_is_not_unzipped() {
        // Unzipping has no limit, so a small download could fill memory.
        let gzip = b"\x1f\x8b\x08\x00<svg".to_vec();
        assert_eq!(
            decode_remote(gzip).unwrap_err(),
            "gzipped images from the web are not shown"
        );
    }

    #[test]
    fn a_web_svg_reads_no_files() {
        let dir = TempDir::new("images-web-svg");
        let jpeg = dir.join("red.jpg");
        std::fs::write(&jpeg, include_bytes!("../tests/fixtures/red-5x3.jpg")).unwrap();
        let body = format!(
            "<image xlink:href='{}' width='5' height='3'/>",
            jpeg.display()
        );
        let data = svg_bytes(5, 3, &body);
        // The same SVG as a file beside the image draws it.
        std::fs::write(dir.join("a.svg"), &data).unwrap();
        let local = load(&dir.join("a.svg")).unwrap();
        let web = decode_remote(data).unwrap();
        assert_eq!(pixels_rgba(&local)[0][3], 255);
        assert!(pixels_rgba(&web).iter().all(|p| p[3] == 0));
    }

    /// `data` as a `data:` URL of type `mime`, every byte escaped.
    fn data_url(mime: &str, data: &[u8]) -> String {
        let escaped: String = data.iter().map(|b| format!("%{b:02X}")).collect();
        format!("data:{mime},{escaped}")
    }

    #[test]
    fn a_web_svg_draws_no_svg_inside_it() {
        // A gzipped SVG of a red 5x3 rectangle, which usvg would unzip with
        // no limit on its size.
        let gzipped = [
            31, 139, 8, 0, 0, 0, 0, 0, 2, 255, 109, 204, 61, 14, 128, 32, 12, 64, 225, 171, 116,
            235, 102, 137, 196, 197, 0, 151, 17, 164, 36, 248, 19, 104, 172, 199, 87, 119, 231,
            247, 229, 185, 126, 101, 184, 183, 186, 119, 143, 44, 114, 206, 68, 170, 58, 168, 29,
            142, 150, 105, 52, 198, 208, 43, 16, 180, 68, 97, 143, 19, 2, 167, 146, 89, 60, 90, 12,
            174, 165, 69, 126, 19, 172, 165, 86, 143, 45, 69, 164, 224, 190, 69, 120, 0, 63, 118,
            209, 12, 106, 0, 0, 0,
        ];
        let jpeg = include_bytes!("../tests/fixtures/red-5x3.jpg");
        let body = format!(
            "<image xlink:href='{}' width='5' height='3'/>\
             <image xlink:href='{}' x='5' width='5' height='3'/>",
            data_url("image/svg+xml", &gzipped),
            data_url("image/jpeg", jpeg),
        );
        let data = svg_bytes(10, 3, &body);
        // As a local file, both are drawn.
        let local = load_bytes("a.svg", &data).unwrap();
        assert!(pixels_rgba(&local).iter().all(|p| p[3] == 255));
        // From the web, the JPEG is drawn but not the SVG.
        let web = pixels_rgba(&decode_remote(data).unwrap());
        assert_eq!(web.len(), 20 * 6);
        for (i, p) in web.iter().enumerate() {
            assert_eq!(p[3] == 255, i % 20 >= 10, "pixel {i}");
        }
    }

    /// The red 5x3 JPEG, its header claiming it is `w` by `h`.
    fn jpeg_claiming(w: u16, h: u16) -> Vec<u8> {
        let mut data = include_bytes!("../tests/fixtures/red-5x3.jpg").to_vec();
        let sof = data.windows(2).position(|m| m == [0xff, 0xc0]).unwrap();
        data[sof + 5..sof + 7].copy_from_slice(&h.to_be_bytes());
        data[sof + 7..sof + 9].copy_from_slice(&w.to_be_bytes());
        data
    }

    #[test]
    fn a_web_jpeg_too_large_to_decode_is_refused_from_its_header() {
        assert_eq!(
            decode_remote(jpeg_claiming(16000, 16000)).unwrap_err(),
            "JPEG too large"
        );
        assert!(decode_remote(jpeg_claiming(5, 3)).is_ok());
    }

    /// [`jpeg_claiming`] with a fill byte before the size, which the decoder
    /// skips. imagesize reads the fill byte as a marker instead, skips 48 KB
    /// on, and finds a 1x1 size hidden in a comment the decoder skips.
    fn jpeg_hiding_its_size(w: u16, h: u16) -> Vec<u8> {
        let data = jpeg_claiming(w, h);
        let sof = data.windows(2).position(|m| m == [0xff, 0xc0]).unwrap();
        let sof_end = sof + 2 + usize::from(u16::from_be_bytes([data[sof + 2], data[sof + 3]]));
        let mut out = [&data[..sof], &[0xff], &data[sof..sof_end]].concat();
        // Where imagesize reads its next marker.
        let at = sof + 2 + usize::from(u16::from_be_bytes([0xc0, data[sof + 2]]));
        let mut comment = vec![0; at - (out.len() + 4)];
        comment.extend([0xff, 0xc0, 0, 17, 8, 0, 1, 0, 1, 0, 0, 0]);
        out.extend([0xff, 0xfe]);
        out.extend(u16::try_from(comment.len() + 2).unwrap().to_be_bytes());
        out.extend(comment);
        out.extend(&data[sof_end..]);
        out
    }

    #[test]
    fn a_jpeg_in_a_web_svg_is_measured_as_its_decoder_reads_it() {
        let hidden = jpeg_hiding_its_size(16000, 16000);
        let size = imagesize::blob_size(&hidden).unwrap();
        assert_eq!((size.width, size.height), (1, 1));
        assert!(web_data("image/jpeg", Arc::new(hidden)).is_none());
        let small = jpeg_hiding_its_size(5, 3);
        assert!(web_data("image/jpeg", Arc::new(small)).is_some());
    }

    #[test]
    fn a_web_svg_draws_no_image_too_large_to_decode() {
        // A black PNG just over the limit, one bit a pixel so it stays small.
        let side = 6400;
        let mut big = Vec::new();
        let mut encoder = png::Encoder::new(&mut big, side, side);
        encoder.set_color(png::ColorType::Grayscale);
        encoder.set_depth(png::BitDepth::One);
        let mut writer = encoder.write_header().unwrap();
        writer
            .write_image_data(&vec![0; (side * side / 8) as usize])
            .unwrap();
        writer.finish().unwrap();
        assert!((side * side) as usize > MAX_PIXELS);
        let small = raster::encode(1, 1, png::ColorType::Grayscale, &[0]).unwrap();
        let body = format!(
            "<image xlink:href='{}' width='5' height='3' preserveAspectRatio='none'/>\
             <image xlink:href='{}' x='5' width='5' height='3' preserveAspectRatio='none'/>",
            data_url("image/png", &big),
            data_url("image/png", &small),
        );
        let web = pixels_rgba(&decode_remote(svg_bytes(10, 3, &body)).unwrap());
        assert_eq!(web.len(), 20 * 6);
        for (i, p) in web.iter().enumerate() {
            assert_eq!(p[3] == 255, i % 20 >= 10, "pixel {i}");
        }
    }

    #[test]
    fn display_maths_is_an_image_unless_it_is_broken() {
        let doc = parse("$$\\frac{1}{2}$$\n\n$$\\notacommand{x}$$\n\ninline $x$\n");
        let keys: Vec<Option<Key>> = doc.blocks.iter().map(key).collect();
        assert!(keys[0].is_some() && keys[1].is_some());
        assert_eq!(keys[2], None);
        let mut images = Images::new((10, 20));
        images.want(
            doc.blocks
                .iter()
                .filter_map(|b| wanted(b, Path::new(".")))
                .collect(),
        );
        settle(&mut images);
        assert!(images.ready(keys[0].as_ref().unwrap()).is_some());
        assert_eq!(images.ready(keys[1].as_ref().unwrap()), None);
    }

    #[test]
    fn images_load_from_the_markdown_directory() {
        let dir = TempDir::new("images");
        std::fs::write(dir.join("a.png"), png(30, 40)).unwrap();
        let doc = parse("![a](a.png)\n\n![gone](missing.png)\n");
        let mut images = Images::new((10, 20));
        images.set_base(&dir);
        images.want(doc.blocks.iter().filter_map(|b| wanted(b, &dir)).collect());
        settle(&mut images);
        let a = images.ready(&file_key("a.png")).unwrap();
        assert_eq!(a.px, (30, 40));
        assert_eq!(images.ready(&file_key("missing.png")), None);
    }

    #[test]
    fn a_file_looked_at_while_it_loads_is_looked_at_once_more() {
        let dir = TempDir::new("images-loading");
        let doc = parse("![d](d.png)\n");
        let (key, _) = wanted(&doc.blocks[0], &dir).unwrap();
        let mut images = Images::new((10, 20));
        images.set_base(&dir);
        // It loads as the file was, and only then is the file looked at.
        let (go, wait) = channel::<()>();
        let job: Job = Box::new(move || {
            wait.recv().unwrap();
            Png::new(png(10, 10))
        });
        images.want(vec![(key.clone(), job)]);
        std::fs::write(dir.join("d.png"), png(200, 200)).unwrap();
        images.look_again(&doc.blocks, &dir);
        go.send(()).unwrap();
        settle(&mut images);
        let ready = images.ready(&file_key("d.png")).unwrap();
        assert_eq!(ready.px, (200, 200));

        // A result for an image that left and came back is dropped.
        let late = Png::new(png(10, 10)).map(Some);
        images.tx.send((key, ready.id + 1, late)).unwrap();
        assert!(!images.receive());
        assert_eq!(images.ready(&file_key("d.png")), Some(ready));
    }

    #[test]
    fn a_file_with_a_new_time_is_a_new_picture() {
        let dir = TempDir::new("images-time");
        let path = dir.join("d.png");
        std::fs::write(&path, png(10, 10)).unwrap();
        let shown = load(&path).unwrap().stamp;
        assert!(shown.is_some());
        let look = || changed(vec![path.clone()], shown);
        assert_eq!(look(), Ok(None));
        // Of the same length.
        std::fs::write(&path, png(20, 20)).unwrap();
        let file = std::fs::File::options().write(true).open(&path).unwrap();
        file.set_modified(SystemTime::UNIX_EPOCH).unwrap();
        assert_eq!(look().unwrap().unwrap().width, 20);
    }

    #[test]
    fn half_a_picture_does_not_replace_the_one_shown() {
        let dir = TempDir::new("images-half");
        let mut data = Vec::new();
        let mut encoder = ::png::Encoder::new(&mut data, 5, 3);
        encoder.set_color(::png::ColorType::Grayscale);
        let mut writer = encoder.write_header().unwrap();
        writer.write_image_data(&[7; 15]).unwrap();
        writer.finish().unwrap();
        let jpeg = include_bytes!("../tests/fixtures/red-5x3.jpg").to_vec();
        let frame = gif::Frame::from_rgb(5, 3, &[9; 45]);
        let gif = gif_bytes(5, 3, &[frame]);
        for (name, data) in [("d.png", data), ("d.jpg", jpeg), ("d.gif", gif)] {
            let path = dir.join(name);
            let look = |data: &[u8]| {
                std::fs::write(&path, data).unwrap();
                changed(vec![path.clone()], Some((None, 0))).unwrap()
            };
            assert!(look(&data).is_some(), "{name}");
            for cut in 1..data.len() - 2 {
                assert!(look(&data[..cut]).is_none(), "{name} {cut}");
            }
        }
    }

    #[test]
    fn a_picture_that_cannot_be_looked_at_keeps_the_one_shown() {
        let dir = TempDir::new("images-loop");
        let path = dir.join("d.png");
        let look = || changed(vec![path.clone()], Some((None, 0)));
        assert!(look().is_err());
        // It is there, but leads to itself.
        std::os::unix::fs::symlink(&path, &path).unwrap();
        assert_eq!(look(), Ok(None));
    }

    #[test]
    fn a_failed_image_is_tried_again_on_the_next_reload() {
        let dir = TempDir::new("images-retry");
        let doc = parse("![d](d.png)\n");
        let want = |images: &mut Images| {
            images.want(doc.blocks.iter().filter_map(|b| wanted(b, &dir)).collect());
            settle(images);
        };
        let mut images = Images::new((10, 20));
        images.set_base(&dir);
        want(&mut images);
        assert_eq!(images.ready(&file_key("d.png")), None);
        std::fs::write(dir.join("d.png"), png(10, 20)).unwrap();
        want(&mut images);
        assert_eq!(images.ready(&file_key("d.png")).unwrap().px, (10, 20));
    }

    #[test]
    fn laid_out_images_and_the_documents_are_kept_apart() {
        let key = |s: &str| Key(s.to_string());
        let mut images = Images::new((10, 20));
        images.want(vec![(key("doc"), job(png(10, 20)))]);
        images.want_laid_out(vec![(key("a"), job(png(10, 20)))]);
        settle(&mut images);
        // A reload keeps the layout's, and a layout the document's.
        images.want(vec![(key("doc"), job(png(10, 20)))]);
        assert!(images.ready(&key("a")).is_some());
        images.want_laid_out(vec![(key("b"), job(png(10, 20)))]);
        settle(&mut images);
        assert!(images.ready(&key("doc")).is_some());
        assert!(images.ready(&key("b")).is_some());
        assert!(images.ready(&key("a")).is_none());
    }

    #[test]
    fn a_failed_laid_out_image_is_not_tried_again_by_the_next_layout() {
        let key = Key("h".to_string());
        let mut images = Images::new((10, 20));
        images.want_laid_out(vec![(key.clone(), Box::new(|| Err("boom".into())))]);
        settle(&mut images);
        images.want_laid_out(vec![(key.clone(), Box::new(|| panic!("tried again")))]);
        settle(&mut images);
        assert!(!images.receive());
        assert_eq!(images.error(&key), Some("boom"));
    }

    #[test]
    fn a_laid_out_image_the_next_layout_drops_is_deleted_from_the_terminal() {
        let key = Key("h".to_string());
        let mut images = Images::new((10, 20));
        images.want_laid_out(vec![(key.clone(), job(png(10, 20)))]);
        settle(&mut images);
        let id = images.ready(&key).unwrap().id;
        let placed = Placement {
            id,
            cols: 1,
            rows: 1,
        };
        images.flush(&mut Vec::new(), &[placed]).unwrap();
        images.want_laid_out(Vec::new());
        let mut out = Vec::new();
        images.flush(&mut out, &[]).unwrap();
        assert!(!commands(out).is_empty());
    }

    /// `data` written to a file and loaded from it.
    fn load_bytes(name: &str, data: &[u8]) -> Result<Png, String> {
        let dir = TempDir::new(&format!("images-load-{name}"));
        let path = dir.join(name);
        std::fs::write(&path, data).unwrap();
        load(&path)
    }

    /// A GIF of `frames` on a screen `width` by `height`.
    fn gif_bytes(width: u16, height: u16, frames: &[gif::Frame]) -> Vec<u8> {
        let mut data = Vec::new();
        let mut encoder = gif::Encoder::new(&mut data, width, height, &[]).unwrap();
        for frame in frames {
            encoder.write_frame(frame).unwrap();
        }
        drop(encoder);
        data
    }

    /// The decoded bytes of `png`, in its own colour type.
    fn decoded(png: &Png) -> Vec<u8> {
        let mut reader = png::Decoder::new(io::Cursor::new(&png.data[..]))
            .read_info()
            .unwrap();
        let mut buf = vec![0; reader.output_buffer_size().unwrap()];
        reader.next_frame(&mut buf).unwrap();
        buf
    }

    /// The RGBA pixel at `x`, `y` of an RGBA PNG.
    fn pixel(png: &Png, x: u32, y: u32) -> [u8; 4] {
        let at = ((y * png.width + x) * 4) as usize;
        decoded(png)[at..at + 4].try_into().unwrap()
    }

    const RED_GREEN: [u8; 6] = [255, 0, 0, 0, 255, 0];

    #[test]
    fn a_gif_shows_its_first_frame() {
        let first = gif::Frame::from_palette_pixels(3, 2, [0, 1, 0, 1, 0, 1], RED_GREEN, None);
        let second = gif::Frame::from_palette_pixels(3, 2, [1; 6], RED_GREEN, None);
        let png = load_bytes("a.gif", &gif_bytes(3, 2, &[first, second])).unwrap();
        assert_eq!((png.width, png.height), (3, 2));
        assert_eq!(pixel(&png, 0, 0), [255, 0, 0, 255]);
        assert_eq!(pixel(&png, 1, 0), [0, 255, 0, 255]);
    }

    #[test]
    fn a_small_gif_frame_sits_on_its_screen() {
        let mut frame = gif::Frame::from_palette_pixels(2, 2, [0, 1, 1, 0], RED_GREEN, Some(1));
        (frame.left, frame.top) = (1, 2);
        let png = load_bytes("small.gif", &gif_bytes(4, 4, &[frame])).unwrap();
        assert_eq!((png.width, png.height), (4, 4));
        assert_eq!(pixel(&png, 0, 0), [0, 0, 0, 0]);
        assert_eq!(pixel(&png, 1, 2), [255, 0, 0, 255]);
        assert_eq!(pixel(&png, 2, 2)[3], 0);
        assert_eq!(pixel(&png, 2, 3), [255, 0, 0, 255]);
    }

    #[test]
    fn a_gif_screen_too_big_fails() {
        let frame = gif::Frame::from_palette_pixels(1, 1, [0], RED_GREEN, None);
        assert!(load_bytes("huge.gif", &gif_bytes(65535, 65535, &[frame])).is_err());
    }

    #[test]
    fn a_gif_screen_grows_to_hold_its_first_frame() {
        let frame = gif::Frame::from_palette_pixels(3, 2, [0; 6], RED_GREEN, None);
        let png = load_bytes("zero.gif", &gif_bytes(0, 0, &[frame])).unwrap();
        assert_eq!((png.width, png.height), (3, 2));
        let mut frame = gif::Frame::from_palette_pixels(3, 2, [0; 6], RED_GREEN, None);
        frame.left = 1;
        let png = load_bytes("wide.gif", &gif_bytes(2, 2, &[frame])).unwrap();
        assert_eq!((png.width, png.height), (4, 2));
        assert_eq!(pixel(&png, 3, 1), [255, 0, 0, 255]);
    }

    /// The fixture is a 5 by 3 red PNG saved as JPEG with
    /// `sips -s format jpeg -s formatOptions 50`.
    #[test]
    fn a_jpeg_loads_at_its_size() {
        let jpeg = include_bytes!("../tests/fixtures/red-5x3.jpg");
        let png = load_bytes("red.jpg", jpeg).unwrap();
        assert_eq!((png.width, png.height), (5, 3));
        let [r, g, b] = pixel_rgb(&png);
        assert!(r > 150 && g < 80 && b < 80, "{r} {g} {b}");
    }

    /// EXIF data whose only tag is `orientation`, in either byte order.
    fn exif_saying(orientation: u8, big: bool) -> Vec<u8> {
        let numbers: [&[u8]; 6] = [
            &[42, 0],
            &[8, 0, 0, 0],
            &[1, 0],
            &[0x12, 1],
            &[3, 0],
            &[1, 0, 0, 0],
        ];
        let mut data = if big { b"MM".to_vec() } else { b"II".to_vec() };
        for number in numbers.into_iter().chain([&[orientation, 0][..]]) {
            let mut number = number.to_vec();
            if big {
                number.reverse();
            }
            data.extend(number);
        }
        // The rest of the value, and no more tags.
        data.extend([0; 6]);
        data
    }

    /// The 5 by 3 JPEG with a block of EXIF data for each of `exif`, before
    /// its own.
    fn jpeg_with(exif: &[&[u8]]) -> Vec<u8> {
        let jpeg = include_bytes!("../tests/fixtures/red-5x3.jpg");
        let mut data = jpeg[..2].to_vec();
        for exif in exif {
            let len = (2 + 6 + exif.len() as u16).to_be_bytes();
            data.extend([&b"\xff\xe1"[..], &len, b"Exif\0\0", *exif].concat());
        }
        data.extend(&jpeg[2..]);
        data
    }

    #[test]
    fn a_jpeg_is_turned_as_its_exif_says() {
        for big in [false, true] {
            for orientation in 0..=9 {
                let data = jpeg_with(&[&exif_saying(orientation, big)]);
                let size = if (5..=8).contains(&orientation) {
                    (3, 5)
                } else {
                    (5, 3)
                };
                for png in [load_bytes("turned.jpg", &data), decode_remote(data.clone())] {
                    let png = png.unwrap();
                    assert_eq!((png.width, png.height), size, "{orientation} {big}");
                    assert!(pixel_rgb(&png)[0] > 150, "{orientation} {big}");
                }
            }
        }
    }

    #[test]
    fn the_first_exif_data_of_a_jpeg_says_how_to_turn_it() {
        let (stored, turned) = (exif_saying(1, false), exif_saying(6, true));
        let rest = b"the rest of a long block";
        for (exif, size) in [
            ([stored.as_slice(), &turned], (5, 3)),
            ([&turned, &stored], (3, 5)),
            ([&turned, rest], (3, 5)),
            ([rest, &turned], (3, 5)),
        ] {
            let png = decode_remote(jpeg_with(&exif)).unwrap();
            assert_eq!((png.width, png.height), size, "{exif:?}");
        }
    }

    #[test]
    fn a_broken_segment_ends_the_search_for_exif_data() {
        let turned = exif_saying(6, false);
        let good = jpeg_with(&[&turned]);
        assert_eq!(exif(&good), Some(turned.as_slice()));
        let end = 2 + 4 + 6 + turned.len();
        for cut in 0..end {
            assert_eq!(exif(&good[..cut]), None, "{cut}");
        }
        // Lengths of nothing, less than their own two bytes, and too much.
        for len in [[0, 0], [0, 1], [0xff, 0xff]] {
            let before = [b"\xff\xd8\xff\xe0", &len[..], &good[2..]].concat();
            assert_eq!(exif(&before), None, "{len:?}");
        }
        // Bytes that fill up the space before a marker.
        let filled = [b"\xff\xd8\xff\xff", &good[2..]].concat();
        assert_eq!(exif(&filled), Some(turned.as_slice()));
    }

    #[test]
    fn each_orientation_is_turned_upright() {
        for (orientation, rows) in [
            (1, "abc def"),
            (2, "cba fed"),
            (3, "fed cba"),
            (4, "def abc"),
            (5, "ad be cf"),
            (6, "da eb fc"),
            (7, "fc eb da"),
            (8, "cf be ad"),
        ] {
            // Two bytes for each pixel, which stay together.
            let double = |s: &str| s.bytes().flat_map(|b| [b, b + 1]).collect::<Vec<_>>();
            let (pixels, (width, _)) = upright(double("abcdef"), (3, 2), 2, orientation);
            let turned: Vec<_> = pixels.chunks(width * 2).map(<[u8]>::to_vec).collect();
            let wanted: Vec<_> = rows.split(' ').map(double).collect();
            assert_eq!(turned, wanted, "{orientation}");
        }
    }

    #[test]
    fn broken_exif_leaves_a_jpeg_as_it_is() {
        let good = exif_saying(6, false);
        assert_eq!(orientation(&good), Some(6));
        for cut in 0..20 {
            assert_eq!(orientation(&good[..cut]), None, "{cut}");
            assert!(
                load_bytes("broken.jpg", &jpeg_with(&[&good[..cut]])).is_ok(),
                "{cut}"
            );
        }
        // Whatever a byte says, nothing outside the data is read.
        for at in 0..good.len() {
            for byte in 0..=u8::MAX {
                let mut bad = good.clone();
                bad[at] = byte;
                orientation(&bad);
            }
        }
        // Another type, and a table past the end.
        for (at, bytes) in [(12, [4, 0].as_slice()), (4, &[0xff; 4])] {
            let mut bad = good.clone();
            bad[at..at + bytes.len()].copy_from_slice(bytes);
            assert_eq!(orientation(&bad), None);
        }
    }

    /// The first pixel of an RGB PNG.
    fn pixel_rgb(png: &Png) -> [u8; 3] {
        decoded(png)[..3].try_into().unwrap()
    }

    #[test]
    fn other_files_and_broken_images_fail() {
        assert!(load_bytes("a.txt", b"hello").is_err());
        assert!(load_bytes("cut.gif", b"GIF89a").is_err());
        assert!(load_bytes("cut.jpg", b"\xff\xd8\xff\xe0").is_err());
        assert!(load_bytes("cut.svg", b"<svg").is_err());
    }

    /// An SVG `width` by `height` holding `body`.
    fn svg_bytes(width: u32, height: u32, body: &str) -> Vec<u8> {
        format!(
            "<svg xmlns='http://www.w3.org/2000/svg' xmlns:xlink='http://www.w3.org/1999/xlink' \
             width='{width}' height='{height}'>{body}</svg>"
        )
        .into_bytes()
    }

    /// Every pixel of an RGBA PNG.
    fn pixels_rgba(png: &Png) -> Vec<[u8; 4]> {
        decoded(png).as_chunks::<4>().0.to_vec()
    }

    #[test]
    fn an_svg_is_drawn_at_twice_its_size() {
        let red = svg_bytes(5, 3, "<rect width='5' height='3' fill='red'/>");
        let png = load_bytes("red.svg", &red).unwrap();
        assert_eq!((png.width, png.height), (10, 6));
        assert!(pixels_rgba(&png).iter().all(|&p| p == [255, 0, 0, 255]));
        // Told by its name, in any case; what it does not cover stays clear.
        let empty = load_bytes("EMPTY.SVG", &svg_bytes(4, 4, "")).unwrap();
        assert!(pixels_rgba(&empty).iter().all(|p| p[3] == 0));
    }

    #[test]
    fn css_variables_give_way_to_their_fallbacks() {
        assert_eq!(
            css_fallbacks("fill=\"var(--ink, #1c1b18)\""),
            "fill=\"#1c1b18\""
        );
        assert_eq!(
            css_fallbacks("var(--a, var(--b, rgb(1, 2, 3))) var(--c)"),
            "rgb(1, 2, 3) var(--c)"
        );
        assert_eq!(css_fallbacks("no vars, var("), "no vars, var(");
        let teal = "<rect width='2' height='2' fill='var(--accent, #0b6e6e)'/>";
        let png = load_bytes("vars.svg", &svg_bytes(2, 2, teal)).unwrap();
        assert_eq!(pixels_rgba(&png)[0], [0x0b, 0x6e, 0x6e, 255]);
    }

    #[test]
    fn deeply_nested_css_variables_do_not_overflow_the_stack() {
        // A web SVG can nest them as deep as it likes.
        let n = 30_000;
        let text = format!("{}red{}", "var(--a, ".repeat(n), ")".repeat(n));
        assert_eq!(css_fallbacks(&text), "red");
    }

    #[test]
    fn many_unclosed_css_variables_take_linear_time() {
        // Each `var(` used to scan to the end of the text for its bracket.
        let text = "var(".repeat(100_000);
        let started = Instant::now();
        assert_eq!(css_fallbacks(&text), text);
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn a_huge_svg_is_drawn_smaller() {
        for shrink in [1, 2, 8] {
            let (_, width, height) = svg_size(40_000.0, 20_000.0, shrink as f32);
            let pixels = u64::from(width * shrink) * u64::from(height * shrink);
            assert!(pixels <= MAX_PIXELS as u64, "{width} x {height}");
            assert_eq!(width, height * 2);
        }
        // Only the smallest is drawn, as the others take seconds.
        let png = draw_svg(&svg_bytes(40_000, 20_000, ""), None, 8.0).unwrap();
        let png = Png::new(png).unwrap();
        assert_eq!((png.width, png.height), (1118, 559));
    }

    #[test]
    fn an_svg_reads_images_beside_it_and_sets_text() {
        let dir = TempDir::new("images-svg");
        std::fs::write(
            dir.join("red.jpg"),
            include_bytes!("../tests/fixtures/red-5x3.jpg"),
        )
        .unwrap();
        let body = "<image xlink:href='red.jpg' width='5' height='3'/>";
        std::fs::write(dir.join("a.svg"), svg_bytes(5, 3, body)).unwrap();
        let text = "<text x='2' y='30' font-family='No Such Font' font-size='24'>Hi</text>";
        std::fs::write(dir.join("t.svg"), svg_bytes(60, 40, text)).unwrap();
        let image = load(&dir.join("a.svg"));
        let text = load(&dir.join("t.svg"));
        let [r, g, b, a] = pixels_rgba(&image.unwrap())[0];
        assert!(r > 150 && g < 80 && b < 80 && a == 255, "{r} {g} {b} {a}");
        // Set in the fallback font, when the machine has one.
        if raster::sans_files().is_some() {
            assert!(pixels_rgba(&text.unwrap()).iter().any(|p| p[3] > 0));
        }
    }

    /// `body` drawn with as much stack as in its own process.
    fn draw_body(body: &str) -> Result<Png, String> {
        draw_body_with(svg::STACK, body)
    }

    fn draw_body_with(stack: usize, body: &str) -> Result<Png, String> {
        let data = svg_bytes(9, 9, body);
        let thread = std::thread::Builder::new().stack_size(stack);
        let drawn = thread.spawn(move || svg(&data, Hrefs::Embedded)).unwrap();
        drawn.join().unwrap()
    }

    fn nested(tag: &str, n: usize) -> String {
        format!(
            "{}{}",
            format!("<{tag}>").repeat(n),
            format!("</{tag}>").repeat(n)
        )
    }

    /// `n` elements of an SVG, each drawn with the next.
    fn chain(tag: &str, property: &str, n: usize) -> String {
        let link = |i: usize| {
            format!(
                "<{tag} id='i{i}' width='9' height='9'>\
                 <path d='M0 0h9v9' {property}='url(#i{})'/></{tag}>",
                i + 1
            )
        };
        let links: String = (0..n).map(link).collect();
        format!("{links}<path d='M0 0h9v9' {property}='url(#i0)'/>")
    }

    #[test]
    fn an_edit_that_takes_an_svg_past_a_limit_is_shown() {
        let dir = TempDir::new("images-limit");
        let path = dir.join("a.svg");
        let shown = Some((None, 0));
        let changed = || changed(vec![path.clone()], shown);
        let whole = svg_bytes(4, 3, "");
        std::fs::write(&path, &whole).unwrap();
        assert!(matches!(changed(), Ok(Some(_))));
        // Half written, so the old one stays.
        std::fs::write(&path, &whole[..whole.len() / 2]).unwrap();
        assert_eq!(changed(), Ok(None));
        std::fs::write(&path, [&whole, svg::tests::LIMIT].concat()).unwrap();
        assert_eq!(changed(), Err(svg::GIVEN_UP.into()));
    }

    #[test]
    fn a_deeply_nested_svg_is_drawn() {
        draw_body(&nested("svg", 1000)).unwrap();
        draw_body(&format!("<text>{}</text>", nested("tspan", 3000))).unwrap();
        draw_body(&chain("clipPath", "clip-path", 2000)).unwrap();
        draw_body(&chain("pattern", "fill", 2000)).unwrap();
    }

    #[test]
    fn an_svg_with_many_flat_clip_paths_is_drawn() {
        let clip = |i| {
            format!(
                "<clipPath id='c{i}'><path d='M0 0h9v9'/></clipPath>\
                 <path d='M0 0h9v9' clip-path='url(#c{i})'/>"
            )
        };
        // On little stack, which runs out if each goes a level deeper. Many
        // more, to fill the usual stack, take seconds.
        let clips: String = (0..2_000).map(clip).collect();
        draw_body_with(svg::STACK / 32, &clips).unwrap();
    }

    #[test]
    fn a_fragment_or_query_is_dropped_only_when_the_file_is_not_there() {
        let dir = TempDir::new("images-suffix");
        std::fs::create_dir_all(dir.join("img")).unwrap();
        std::fs::write(dir.join("img/logo.png"), png(10, 20)).unwrap();
        std::fs::write(dir.join("issue#12.png"), png(30, 40)).unwrap();
        std::fs::write(dir.join("a#b.png"), png(50, 60)).unwrap();
        std::fs::write(dir.join("both.png#a"), png(70, 80)).unwrap();
        std::fs::write(dir.join("both.png"), png(10, 20)).unwrap();
        std::fs::create_dir_all(dir.join("gone")).unwrap();
        let srcs = [
            "img/logo.png#gh-dark-mode-only",
            "img/logo.png?raw=true",
            "img/logo.png?raw=true#top",
            "issue#12.png",
            "a%23b.png",
            "both.png#a",
            "gone#x.png",
        ];
        let md: String = srcs.iter().map(|src| format!("![x]({src})\n\n")).collect();
        let doc = parse(&md);
        let mut images = Images::new((10, 20));
        images.set_base(&dir);
        images.want(doc.blocks.iter().filter_map(|b| wanted(b, &dir)).collect());
        settle(&mut images);
        let px = |src| images.ready(&file_key(src)).map(|r| r.px);
        assert_eq!(px("img/logo.png#gh-dark-mode-only"), Some((10, 20)));
        assert_eq!(px("img/logo.png?raw=true"), Some((10, 20)));
        assert_eq!(px("img/logo.png?raw=true#top"), Some((10, 20)));
        // A file whose name has a # in it is read as it is written.
        assert_eq!(px("issue#12.png"), Some((30, 40)));
        assert_eq!(px("a%23b.png"), Some((50, 60)));
        assert_eq!(px("both.png#a"), Some((70, 80)));
        // A folder is not an image: the error is about the path as written.
        let error = images.error(&file_key("gone#x.png")).unwrap();
        assert!(error.contains("gone#x.png"), "{error}");
    }

    #[test]
    fn escaped_paths_are_decoded() {
        let dir = TempDir::new("images-escape");
        std::fs::write(dir.join("my diagram.png"), png(10, 20)).unwrap();
        let doc = parse("![d](my%20diagram.png)\n");
        let mut images = Images::new((10, 20));
        images.set_base(&dir);
        images.want(doc.blocks.iter().filter_map(|b| wanted(b, &dir)).collect());
        settle(&mut images);
        assert!(images.ready(&file_key("my%20diagram.png")).is_some());
        assert_eq!(percent_decode("a%2"), Some("a%2".into()));
        assert_eq!(percent_decode("%e6%97%a5.png"), Some("日.png".into()));
        assert_eq!(percent_decode("plain.png"), None);
    }

    #[test]
    fn upload_once_then_place_only_when_the_size_changes() {
        let mut images = Images::new((10, 20));
        images.request(file_key("a.png"), job(png(100, 40)));
        settle(&mut images);
        let id = images.ready(&file_key("a.png")).unwrap().id;
        let at = |cols, rows| [Placement { id, cols, rows }];

        let mut out = Vec::new();
        images.flush(&mut out, &at(10, 2)).unwrap();
        assert_eq!(
            commands(out),
            vec![
                format!("\x1b_Ga=t,f=100,i={id},q=2,m=0"),
                format!("\x1b_Ga=p,U=1,i={id},p=1,c=10,r=2,q=2"),
            ]
        );
        // A redraw at the same size sends nothing.
        let mut out = Vec::new();
        images.flush(&mut out, &at(10, 2)).unwrap();
        assert!(out.is_empty());
        // A resize places it again without sending the data.
        let mut out = Vec::new();
        images.flush(&mut out, &at(5, 1)).unwrap();
        assert_eq!(
            commands(out),
            vec![format!("\x1b_Ga=p,U=1,i={id},p=1,c=5,r=1,q=2")]
        );
    }

    #[test]
    fn shared_memory_uploads_name_an_object_removed_on_exit() {
        let mut images = Images::new((10, 20));
        images.use_shared_memory(true);
        let data = png(100, 40);
        images.request(file_key("a.png"), job(data.clone()));
        settle(&mut images);
        let id = images.ready(&file_key("a.png")).unwrap().id;
        let mut out = Vec::new();
        images
            .flush(
                &mut out,
                &[Placement {
                    id,
                    cols: 10,
                    rows: 2,
                }],
            )
            .unwrap();
        let [(name, _)] = images.objects.as_slice() else {
            panic!("one object: {:?}", images.objects);
        };
        let name = name.clone();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            format!(
                "\x1b_Ga=t,f=100,t=s,S={},i={id},q=2;{}\x1b\\\
                 \x1b_Ga=p,U=1,i={id},p=1,c=10,r=2,q=2\x1b\\",
                data.len(),
                kitty::base64(name.as_bytes())
            )
        );
        // No terminal read it here: it is still there until exit.
        let open = || {
            let c_name = std::ffi::CString::new(name.as_str()).unwrap();
            // SAFETY: c_name is a valid C string; the descriptor is closed.
            unsafe {
                let fd = libc::shm_open(c_name.as_ptr(), libc::O_RDONLY, 0 as libc::c_uint);
                if fd >= 0 {
                    libc::close(fd);
                }
                fd >= 0
            }
        };
        assert!(open());
        images.delete_all(&mut Vec::new()).unwrap();
        assert!(images.objects.is_empty());
        assert!(!open());
    }

    /// A writer that fails every write, as when the terminal has gone.
    struct Gone;

    impl Write for Gone {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Err(io::ErrorKind::BrokenPipe.into())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn an_object_whose_upload_failed_is_still_removed() {
        let mut images = Images::new((10, 20));
        images.use_shared_memory(true);
        images.request(file_key("a.png"), job(png(10, 20)));
        settle(&mut images);
        let id = images.ready(&file_key("a.png")).unwrap().id;
        let at = [Placement {
            id,
            cols: 1,
            rows: 1,
        }];
        assert!(images.flush(&mut Gone, &at).is_err());
        assert_eq!(images.objects.len(), 1, "the object is not tracked");
        images.delete_all(&mut Vec::new()).unwrap();
        assert!(images.objects.is_empty());
    }

    #[test]
    fn unread_objects_are_removed_after_a_while() {
        let mut images = Images::new((10, 20));
        let old = kitty::shm::create(b"old").unwrap();
        let new = kitty::shm::create(b"new").unwrap();
        // No Instant is made by subtracting: soon after boot that fails.
        let sent = Instant::now();
        let later = sent + SHARED_MEMORY_KEEP / 2;
        images.objects = vec![(old.clone(), sent), (new.clone(), later)];
        images.unlink_objects(sent + SHARED_MEMORY_KEEP, SHARED_MEMORY_KEEP);
        assert_eq!(images.objects, vec![(new.clone(), later)]);
        // Nothing sent just now is removed.
        images.unlink_objects(later, SHARED_MEMORY_KEEP);
        assert_eq!(images.objects.len(), 1);
        images.unlink_objects(later, Duration::ZERO);
        assert!(images.objects.is_empty());
        // Both are gone.
        for name in [old, new] {
            let c_name = std::ffi::CString::new(name).unwrap();
            // SAFETY: c_name is a valid C string; the descriptor is closed.
            let fd = unsafe { libc::shm_open(c_name.as_ptr(), libc::O_RDONLY, 0 as libc::c_uint) };
            assert!(fd < 0);
        }
    }

    #[test]
    fn images_that_leave_are_deleted_once() {
        let mut images = Images::new((10, 20));
        images.request(file_key("a.png"), job(png(10, 20)));
        images.request(file_key("b.png"), job(png(10, 20)));
        settle(&mut images);
        let a = images.ready(&file_key("a.png")).unwrap().id;
        let b = images.ready(&file_key("b.png")).unwrap().id;
        assert_ne!(a, b);
        let mut out = Vec::new();
        let both = [
            Placement {
                id: a,
                cols: 1,
                rows: 1,
            },
            Placement {
                id: b,
                cols: 1,
                rows: 1,
            },
        ];
        images.flush(&mut out, &both).unwrap();

        // b stays; a was uploaded, so it is deleted.
        images.want(vec![(file_key("b.png"), job(png(10, 20)))]);
        assert_eq!(images.ready(&file_key("a.png")), None);
        let mut out = Vec::new();
        images.flush(&mut out, &both[1..]).unwrap();
        assert_eq!(commands(out), vec![format!("\x1b_Ga=d,d=I,i={a},q=2")]);

        let mut out = Vec::new();
        images.delete_all(&mut out).unwrap();
        assert_eq!(commands(out), vec![format!("\x1b_Ga=d,d=I,i={b},q=2")]);
        let mut out = Vec::new();
        images.delete_all(&mut out).unwrap();
        assert!(out.is_empty());
    }

    #[test]
    fn an_image_never_laid_out_is_never_sent() {
        let mut images = Images::new((10, 20));
        images.request(file_key("a.png"), job(png(10, 20)));
        settle(&mut images);
        let mut out = Vec::new();
        images.flush(&mut out, &[]).unwrap();
        images.delete_all(&mut out).unwrap();
        assert!(out.is_empty());
    }

    #[test]
    fn text_mode_makes_no_images_and_sends_nothing() {
        let mut images = Images::text();
        images.want(vec![(file_key("a.png"), job(png(10, 20)))]);
        images.request(file_key("b.png"), job(png(10, 20)));
        assert!(images.entries.is_empty());
        assert!(!images.receive());
        assert_eq!(images.ready(&file_key("a.png")), None);
        let mut out = Vec::new();
        images.flush(&mut out, &[]).unwrap();
        images.delete_all(&mut out).unwrap();
        assert!(out.is_empty());
    }

    #[test]
    fn a_job_that_panics_fails_with_a_short_error() {
        let mut images = Images::new((10, 20));
        images.request(
            file_key("a.png"),
            Box::new(|| panic!("index out of range\nmore")),
        );
        images.request(file_key("b.png"), Box::new(|| panic!("bad {}", 7)));
        images.request(file_key("c.png"), Box::new(|| std::panic::panic_any(1)));
        settle(&mut images);
        assert_eq!(
            images.error(&file_key("a.png")),
            Some("crashed: index out of range")
        );
        assert_eq!(images.error(&file_key("b.png")), Some("crashed: bad 7"));
        assert_eq!(images.error(&file_key("c.png")), Some("crashed"));
    }

    #[test]
    fn uploaded_tracks_the_images_in_the_terminal() {
        let mut images = Images::new((10, 20));
        images.request(file_key("a.png"), job(png(10, 20)));
        settle(&mut images);
        let id = images.ready(&file_key("a.png")).unwrap().id;
        let uploaded = images.uploaded();
        let mut out = Vec::new();
        uploaded.delete_all(&mut out).unwrap();
        assert!(out.is_empty());

        let at = [Placement {
            id,
            cols: 1,
            rows: 1,
        }];
        images.flush(&mut Vec::new(), &at).unwrap();
        let mut out = Vec::new();
        uploaded.delete_all(&mut out).unwrap();
        assert_eq!(commands(out), vec![format!("\x1b_Ga=d,d=I,i={id},q=2")]);

        images.delete_all(&mut Vec::new()).unwrap();
        let mut out = Vec::new();
        uploaded.delete_all(&mut out).unwrap();
        assert!(out.is_empty());
    }

    #[test]
    fn the_panic_hook_removes_objects_the_terminal_did_not_read() {
        let mut images = Images::new((10, 20));
        images.use_shared_memory(true);
        images.request(file_key("a.png"), job(png(10, 20)));
        settle(&mut images);
        let id = images.ready(&file_key("a.png")).unwrap().id;
        let at = [Placement {
            id,
            cols: 1,
            rows: 1,
        }];
        let uploaded = images.uploaded();
        images.flush(&mut Vec::new(), &at).unwrap();
        let [(name, _)] = images.objects.as_slice() else {
            panic!("one object: {:?}", images.objects);
        };
        let exists = |name: &str| {
            let c_name = std::ffi::CString::new(name).unwrap();
            // SAFETY: c_name is a valid C string; the descriptor is closed.
            unsafe {
                let fd = libc::shm_open(c_name.as_ptr(), libc::O_RDONLY, 0 as libc::c_uint);
                if fd >= 0 {
                    libc::close(fd);
                }
                fd >= 0
            }
        };
        assert!(exists(name));
        // What the panic hook does, here with the terminal gone too.
        assert!(uploaded.delete_all(&mut Gone).is_err());
        assert!(!exists(name));
        assert!(lock(&uploaded.objects).is_empty());
    }

    #[test]
    fn a_result_for_an_image_that_left_is_dropped() {
        let mut images = Images::new((10, 20));
        images.request(file_key("a.png"), job(png(10, 20)));
        images.want(Vec::new());
        std::thread::sleep(Duration::from_millis(50));
        assert!(!images.receive());
        assert_eq!(images.ready(&file_key("a.png")), None);
    }

    #[test]
    fn only_a_job_thread_is_in_a_job() {
        assert!(!in_job());
        let thread = std::thread::Builder::new().name(JOB_THREAD.into());
        assert!(thread.spawn(in_job).unwrap().join().unwrap());
    }

    #[test]
    fn a_panic_with_no_first_line_is_just_a_crash() {
        assert_eq!(panicked(&""), "crashed");
        assert_eq!(panicked(&String::from("\nsecond")), "crashed");
        assert_eq!(panicked(&"first\nsecond"), "crashed: first");
    }

    #[test]
    fn image_ids_go_round_after_the_last() {
        let mut images = Images::new((10, 20));
        images.next_id = kitty::MAX_ID - 1;
        for name in ["a", "b", "c"] {
            images.request(Key(format!("test:{name}")), job(png(1, 1)));
        }
        let id = |name: &str| images.entries[&Key(format!("test:{name}"))].id;
        assert_eq!(
            [id("a"), id("b"), id("c")],
            [kitty::MAX_ID - 1, kitty::MAX_ID, 1]
        );
        settle(&mut images);
    }

    #[test]
    fn images_inside_other_blocks_are_wanted() {
        let md = "> ![q](q.png)\n\n- ![l](l.png)\n\nterm\n: ![d](d.png)\n\n\
                  <details><summary>s</summary>\n\n![s](s.png)\n\n</details>\n\n\
                  > [!note]\n> ![c](c.png)\n";
        let mut doc = parse(md);
        let embedded = parse("![e](e.png)\n");
        doc.blocks.push(Block {
            kind: BlockKind::Embed {
                title: "e".into(),
                link: crate::doc::Link::from("e"),
                doc: embedded,
            },
            span: 0..0,
        });
        let base = Path::new("/notes");
        let mut out = Vec::new();
        wanted_in(&doc.blocks, base, &mut out);
        let keys: Vec<String> = out.into_iter().map(|(key, _)| key.0).collect();
        let want: Vec<String> = ["q", "l", "d", "s", "c", "e"]
            .iter()
            .map(|n| path_key(base, &format!("{n}.png")).0)
            .collect();
        assert_eq!(keys, want);
    }

    #[test]
    fn a_mermaid_diagram_is_wanted() {
        let doc = parse("```mermaid\ngraph TD; a-->b\n```\n");
        let (key, _) = wanted(&doc.blocks[0], Path::new(".")).unwrap();
        assert!(key.0.starts_with("mermaid:"), "{key:?}");
    }

    #[test]
    fn text_is_not_an_svg() {
        assert!(!looks_like_svg(b"just some text"));
        assert!(looks_like_svg(b"<?xml?><svg/>"));
    }

    #[test]
    fn a_jpeg_as_large_as_allowed_loads() {
        let data = include_bytes!("../tests/fixtures/red-5x3.jpg");
        assert!(jpeg(data, 15).is_ok());
        assert_eq!(jpeg(data, 14).unwrap_err(), "JPEG too large");
    }

    #[test]
    fn fit_shrinks_only_past_the_limits() {
        // Exactly the widest allowed, with part of a row left over: as it is.
        assert_eq!(fit((79, 20), (8, 16), 10), Some((10, 2)));
        // Exactly the most rows a placeholder can address.
        let limit = u32::from(kitty::MAX_CELLS);
        let h = (limit - 1) * 16 + 1;
        assert_eq!(fit((8, h), (8, 16), 10), Some((1, kitty::MAX_CELLS)));
    }

    /// A GIF header for an image `w` by `h` pixels; enough to be measured.
    fn gif_header(w: u16, h: u16) -> Vec<u8> {
        let mut data = b"GIF89a".to_vec();
        data.extend(w.to_le_bytes());
        data.extend(h.to_le_bytes());
        data.extend([0, 0, 0]);
        data
    }

    /// A WebP header for an image `w` by `h` pixels; enough to be measured.
    fn webp_header(w: u32, h: u32) -> Vec<u8> {
        let mut data = b"RIFF\0\0\0\0WEBPVP8X\x0a\0\0\0\0\0\0\0".to_vec();
        data.extend(&(w - 1).to_le_bytes()[..3]);
        data.extend(&(h - 1).to_le_bytes()[..3]);
        data
    }

    #[test]
    fn a_web_svg_draws_gifs_webps_and_pngs_as_large_as_allowed() {
        use resvg::usvg::ImageKind;
        let data = |bytes: Vec<u8>| Arc::new(bytes);
        let gif = web_data("image/gif", data(gif_header(4, 3)));
        assert!(matches!(gif, Some(ImageKind::GIF(_))));
        let webp = web_data("image/webp", data(webp_header(4, 3)));
        assert!(matches!(webp, Some(ImageKind::WEBP(_))));
        // 8000 by 5000 is exactly the most pixels allowed.
        let largest = web_data("image/png", data(png(8000, 5000)));
        assert!(matches!(largest, Some(ImageKind::PNG(_))));
        assert!(web_data("image/png", data(png(8000, 5001))).is_none());
    }

    #[test]
    fn css_fallbacks_need_no_space_after_the_comma() {
        assert_eq!(css_fallbacks("fill:var(--x,red)"), "fill:red");
    }

    #[test]
    fn placements_of_unknown_or_failed_images_send_nothing() {
        let mut images = Images::new((10, 20));
        images.request(Key("test:bad".into()), Box::new(|| Err("broken".into())));
        settle(&mut images);
        let failed = images.entries[&Key("test:bad".into())].id;
        let mut out = Vec::new();
        let placements = [failed, failed.wrapping_add(1)].map(|id| Placement {
            id,
            cols: 1,
            rows: 1,
        });
        assert!(!images.flush(&mut out, &placements).unwrap());
        assert!(out.is_empty());
    }

    /// Small valid images of the kinds made of pixels.
    fn small_images() -> Vec<Vec<u8>> {
        let gray = raster::encode(3, 2, png::ColorType::Grayscale, &[90; 6]).unwrap();
        let rgba = raster::encode(4, 4, png::ColorType::Rgba, &[200; 64]).unwrap();
        let mut frame = gif::Frame::from_palette_pixels(3, 2, [0, 1, 0, 1, 0, 1], RED_GREEN, None);
        (frame.left, frame.top) = (2, 1);
        let plain = gif_bytes(4, 4, &[frame.clone()]);
        frame.interlaced = true;
        frame.transparent = Some(1);
        let interlaced = gif_bytes(4, 4, &[frame.clone(), frame]);
        let jpeg = include_bytes!("../tests/fixtures/red-5x3.jpg").to_vec();
        vec![gray, rgba, plain, interlaced, jpeg]
    }

    #[test]
    fn fuzz_images() {
        let seeds = small_images();
        let image = |rng: &mut fuzz::Rng| {
            let mut data = seeds[rng.below(seeds.len())].clone();
            fuzz::damage_bytes(rng, &mut data, 6);
            if data.starts_with(b"GIF8") && data.len() > 10 && !rng.one_in(50) {
                // Most screens are kept small, as a large one takes long.
                (data[7], data[9]) = (0, 0);
            }
            data
        };
        fuzz::run(150, image, |rng, data| {
            let png = decode_remote(data.clone());
            let bitmap = png.as_ref().ok().and_then(|p| Bitmap::decode(&p.data));
            if let (Ok(png), Some(bitmap)) = (&png, &bitmap) {
                assert_eq!((png.width, png.height), (bitmap.width, bitmap.height));
            }
            // A PNG is shown as it came; the rest are made into one here.
            if let Ok(png) = &png {
                assert!(data.starts_with(b"\x89PNG") || bitmap.is_some());
                let most = 1 + rng.below(100) as u16;
                if let Some((cols, rows)) = fit((png.width, png.height), (8, 16), most) {
                    assert!((1..=most).contains(&cols), "{cols} columns of {most}");
                    assert!((1..=kitty::MAX_CELLS).contains(&rows), "{rows} rows");
                }
            }
            if let (Ok(size), Ok(png)) = (jpeg_size(data), jpeg(data, 1_000_000)) {
                assert_eq!(size, (png.width as usize, png.height as usize));
            }
            for mime in ["image/png", "image/gif", "image/webp", "image/jpeg"] {
                web_data(mime, Arc::new(data.clone()));
            }
        });
    }

    #[test]
    fn fuzz_css_and_paths() {
        const PARTS: &[&str] = &[
            "var(", "var(--x", ",", ")", "(", " ", "red", "日", "\u{3000}", "%", "%20", "%ff",
            "%+1", "#", "?", "/",
        ];
        let text = |rng: &mut fuzz::Rng| -> String {
            (0..rng.below(20)).map(|_| rng.pick(PARTS)).collect()
        };
        fuzz::run(2000, text, |_, text| {
            assert!(css_fallbacks(text).len() <= text.len());
            percent_decode(text);
            assert!(candidates(text).next().is_some());
        });
    }
}
