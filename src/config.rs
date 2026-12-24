//! The config file, `~/.config/smd/config.toml` (or under
//! `$XDG_CONFIG_HOME`). Every setting is optional:
//!
//! ```toml
//! # Opened when smd is run with no file.
//! home = "~/notes/HOME.md"
//! # What following a web link does: "open", "copy" or "ignore".
//! web_links = "open"
//! # The colour code blocks are drawn on when the terminal does not say
//! # what its background is.
//! code_background = "#20242a"
//! # Whether smd takes the mouse, to follow clicked links and scroll with
//! # the wheel. Without it, links are hyperlinks the terminal opens.
//! mouse = true
//! # Whether task checkboxes can be ticked: "toggle" or "read_only".
//! tasks = "toggle"
//! # Whether images on the web (http and https) are fetched and shown.
//! # `--remote-images` and `--no-remote-images` override it.
//! remote_images = false
//! # What draws mermaid diagrams: "builtin" or "mmdc".
//! mermaid = "builtin"
//! # The widest the text gets, in columns, and where it sits when the
//! # window is wider: "centre" or "left".
//! max_width = 100
//! align = "centre"
//! # How headings are drawn: "auto", "image" or "text".
//! headings = "auto"
//!
//! # Keys for each action. Naming an action replaces its default keys.
//! [keys]
//! next_link = ["tab", "n"]
//! back = ["backspace", "h"]
//! ```

use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use serde::Deserialize;

use crate::heading;
use crate::mermaid::Renderer;
use crate::theme::Rgb;

/// What the reader can do from the keyboard.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Action {
    Quit,
    Down,
    Up,
    HalfDown,
    HalfUp,
    PageDown,
    PageUp,
    Top,
    Bottom,
    NextLink,
    PrevLink,
    Follow,
    Toggle,
    Back,
    Forward,
    Search,
    NextMatch,
    PrevMatch,
    Reload,
    Help,
}

impl Action {
    /// The action's name as the config's `[keys]` and the help write it.
    pub fn name(self) -> &'static str {
        match self {
            Action::Quit => "quit",
            Action::Down => "down",
            Action::Up => "up",
            Action::HalfDown => "half_down",
            Action::HalfUp => "half_up",
            Action::PageDown => "page_down",
            Action::PageUp => "page_up",
            Action::Top => "top",
            Action::Bottom => "bottom",
            Action::NextLink => "next_link",
            Action::PrevLink => "prev_link",
            Action::Follow => "follow",
            Action::Toggle => "toggle",
            Action::Back => "back",
            Action::Forward => "forward",
            Action::Search => "search",
            Action::NextMatch => "next_match",
            Action::PrevMatch => "prev_match",
            Action::Reload => "reload",
            Action::Help => "help",
        }
    }

    /// The keys an action has when the config does not name it.
    fn defaults(self) -> &'static [&'static str] {
        match self {
            Action::Quit => &["q", "esc", "ctrl-c"],
            Action::Down => &["j", "down"],
            Action::Up => &["k", "up"],
            Action::HalfDown => &["ctrl-d"],
            Action::HalfUp => &["ctrl-u"],
            Action::PageDown => &["space", "pagedown", "ctrl-f"],
            Action::PageUp => &["pageup", "ctrl-b"],
            Action::Top => &["g", "home"],
            Action::Bottom => &["G", "end"],
            Action::NextLink => &["tab"],
            Action::PrevLink => &["shift-tab"],
            Action::Follow => &["enter"],
            Action::Toggle => &["x"],
            Action::Back => &["backspace", "H", "alt-left"],
            Action::Forward => &["L", "alt-right"],
            Action::Search => &["/"],
            Action::NextMatch => &["n"],
            Action::PrevMatch => &["N"],
            Action::Reload => &["r"],
            Action::Help => &["?"],
        }
    }

    /// Every default key name, for checking the help lists them.
    #[cfg(test)]
    pub fn all_default_keys() -> Vec<&'static str> {
        Action::ALL
            .into_iter()
            .flat_map(|a| a.defaults().iter().copied())
            .collect()
    }

    /// Every action, in the order the help lists them.
    pub(crate) const ALL: [Action; 20] = [
        Action::Quit,
        Action::Down,
        Action::Up,
        Action::HalfDown,
        Action::HalfUp,
        Action::PageDown,
        Action::PageUp,
        Action::Top,
        Action::Bottom,
        Action::NextLink,
        Action::PrevLink,
        Action::Follow,
        Action::Toggle,
        Action::Back,
        Action::Forward,
        Action::Search,
        Action::NextMatch,
        Action::PrevMatch,
        Action::Reload,
        Action::Help,
    ];
}

impl<'de> Deserialize<'de> for Action {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Action, D::Error> {
        let name = String::deserialize(d)?;
        Action::ALL
            .into_iter()
            .find(|a| a.name() == name)
            .ok_or_else(|| {
                let names: Vec<&str> = Action::ALL.into_iter().map(Action::name).collect();
                let names = names.join(", ");
                serde::de::Error::custom(format!(
                    "unknown action \"{name}\", expected one of {names}"
                ))
            })
    }
}

/// What following a web link does.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WebLinks {
    /// Open it with the system's opener, `open` or `xdg-open`.
    #[default]
    Open,
    /// Copy it to the clipboard through the terminal (OSC 52).
    Copy,
    /// Do nothing.
    Ignore,
}

/// Whether task checkboxes can be ticked.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Tasks {
    /// Tab and Enter, or a click, tick and untick them in the file, when
    /// smd can write to it.
    #[default]
    Toggle,
    /// They are only shown.
    ReadOnly,
}

/// Where the text sits when the window is wider than `max_width`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Align {
    /// In the middle of the window.
    #[default]
    #[serde(alias = "center")]
    Centre,
    /// At the left edge.
    Left,
}

/// The named keys, as the config spells them in lower case.
const NAMED_KEYS: &[(&str, KeyCode)] = &[
    ("enter", KeyCode::Enter),
    ("return", KeyCode::Enter),
    ("tab", KeyCode::Tab),
    ("shift-tab", KeyCode::BackTab),
    ("backtab", KeyCode::BackTab),
    ("backspace", KeyCode::Backspace),
    ("esc", KeyCode::Esc),
    ("escape", KeyCode::Esc),
    ("space", KeyCode::Char(' ')),
    ("up", KeyCode::Up),
    ("down", KeyCode::Down),
    ("left", KeyCode::Left),
    ("right", KeyCode::Right),
    ("home", KeyCode::Home),
    ("end", KeyCode::End),
    ("pageup", KeyCode::PageUp),
    ("pagedown", KeyCode::PageDown),
    ("delete", KeyCode::Delete),
    ("insert", KeyCode::Insert),
];

/// Whether a key name starts with `ctrl-` and `alt-`, in any order, and the
/// rest of it.
fn modifiers(name: &str) -> (bool, bool, &str) {
    let (mut ctrl, mut alt, mut rest) = (false, false, name);
    loop {
        if let Some(r) = rest.strip_prefix("ctrl-") {
            ctrl = true;
            rest = r;
        } else if let Some(r) = rest.strip_prefix("alt-") {
            alt = true;
            rest = r;
        } else {
            return (ctrl, alt, rest);
        }
    }
}

/// The key code a name without modifiers stands for: a character, a named
/// key in any case, or `f1` to `f24`.
fn key_code(name: &str) -> Option<KeyCode> {
    let mut chars = name.chars();
    if let (Some(c), None) = (chars.next(), chars.next()) {
        return Some(KeyCode::Char(c));
    }
    let lower = name.to_ascii_lowercase();
    if let Some(&(_, code)) = NAMED_KEYS.iter().find(|(n, _)| *n == lower) {
        return Some(code);
    }
    match lower.strip_prefix('f')?.parse::<u8>().ok()? {
        n @ 1..=24 => Some(KeyCode::F(n)),
        _ => None,
    }
}

/// A key as the config names it: a key code and the modifiers that matter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct Key {
    code: KeyCode,
    ctrl: bool,
    alt: bool,
}

impl Key {
    /// Read a key name: a character (`j`, `G`, `?`), a named key (`enter`,
    /// `tab`, `space`, `pagedown`, `f1`…), either after `ctrl-` or `alt-`,
    /// and `shift-tab`.
    fn parse(name: &str) -> Result<Key, String> {
        let (ctrl, alt, rest) = modifiers(name);
        let code = key_code(rest).ok_or_else(|| format!("unknown key \"{name}\""))?;
        Ok(Key::new(code, ctrl, alt))
    }

    /// The key a key press is. Shift is part of the character it makes, so
    /// it is not kept.
    fn of(event: KeyEvent) -> Key {
        Key::new(
            event.code,
            event.modifiers.contains(KeyModifiers::CONTROL),
            event.modifiers.contains(KeyModifiers::ALT),
        )
    }

    /// A key, with a control letter in lower case, so a config's `ctrl-C`
    /// and a terminal's ctrl-c sent as `c` or `C` are all the same key.
    fn new(code: KeyCode, ctrl: bool, alt: bool) -> Key {
        let code = match code {
            KeyCode::Char(c) if ctrl => KeyCode::Char(c.to_ascii_lowercase()),
            code => code,
        };
        Key { code, ctrl, alt }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    home: Option<String>,
    #[serde(default)]
    web_links: WebLinks,
    code_background: Option<String>,
    mouse: Option<bool>,
    #[serde(default)]
    remote_images: bool,
    #[serde(default)]
    mermaid: Renderer,
    #[serde(default)]
    tasks: Tasks,
    max_width: Option<u16>,
    #[serde(default)]
    align: Align,
    #[serde(default)]
    headings: heading::Mode,
    #[serde(default)]
    keys: HashMap<Action, Vec<String>>,
}

#[derive(Debug)]
pub struct Config {
    /// The note to open when smd is given no file.
    pub home: Option<PathBuf>,
    pub web_links: WebLinks,
    /// The colour to draw code blocks on when the terminal does not say
    /// what its background is.
    pub code_background: Option<Rgb>,
    /// Whether smd takes the mouse, to follow clicked links and scroll.
    pub mouse: bool,
    /// Whether images on the web are fetched and shown.
    pub remote_images: bool,
    /// What draws mermaid diagrams.
    pub mermaid: Renderer,
    /// Whether task checkboxes can be ticked.
    pub tasks: Tasks,
    /// The widest the text gets, in columns; none for the whole window.
    pub max_width: Option<u16>,
    /// Where the text sits when the window is wider than `max_width`.
    pub align: Align,
    /// How headings are drawn.
    pub headings: heading::Mode,
    keys: HashMap<Key, Action>,
    /// Each action's keys, named as the config or the defaults write them.
    names: HashMap<Action, Vec<String>>,
}

impl Default for Config {
    fn default() -> Config {
        Config::from_str("").expect("the defaults are valid")
    }
}

impl Config {
    /// Read the config file. A missing file gives the defaults; one that
    /// cannot be read or has a mistake in it is an error that names it.
    pub fn load() -> Result<Config, String> {
        Config::load_from(path(), |p| std::fs::read_to_string(p))
    }

    /// `load` for a given path and a way to read it.
    fn load_from(
        path: Option<PathBuf>,
        read: impl FnOnce(&Path) -> std::io::Result<String>,
    ) -> Result<Config, String> {
        let Some(path) = path else {
            return Ok(Config::default());
        };
        match read(&path) {
            Ok(text) => Config::from_str(&text).map_err(|e| format!("{}: {e}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Config::default()),
            Err(e) => Err(format!("{}: {e}", path.display())),
        }
    }

    pub(crate) fn from_str(text: &str) -> Result<Config, String> {
        let file: File = toml::from_str(text).map_err(|e| e.message().to_string())?;
        let mut keys = HashMap::new();
        let mut key_names: HashMap<Action, Vec<String>> = HashMap::new();
        // The search and help keys came after configs were written that may use
        // them, so they give way to a key the config names.
        let named: Vec<Key> = file
            .keys
            .values()
            .flatten()
            .flat_map(|n| Key::parse(n))
            .collect();
        for action in Action::ALL {
            let given = file.keys.get(&action);
            let names: Vec<&str> = match given {
                Some(names) => names.iter().map(String::as_str).collect(),
                None => action.defaults().to_vec(),
            };
            for name in names {
                let key = Key::parse(name)?;
                let newer = matches!(
                    action,
                    Action::Search | Action::NextMatch | Action::PrevMatch | Action::Help
                );
                if given.is_none() && newer && named.contains(&key) {
                    continue;
                }
                match keys.insert(key, action) {
                    Some(other) if other != action => {
                        return Err(format!(
                            "key \"{name}\" is set for both {} and {}",
                            other.name(),
                            action.name()
                        ));
                    }
                    // The same key again, perhaps spelt another way.
                    Some(_) => {}
                    None => key_names.entry(action).or_default().push(name.to_string()),
                }
            }
        }
        let code_background = match file.code_background.as_deref() {
            Some(colour) => Some(parse_colour(colour).ok_or_else(|| {
                format!("code_background \"{colour}\" is not a colour like \"#20242a\"")
            })?),
            None => None,
        };
        if file.max_width == Some(0) {
            return Err("max_width must be more than 0".to_string());
        }
        Ok(Config {
            home: file.home.as_deref().map(expand_home),
            web_links: file.web_links,
            code_background,
            mouse: file.mouse.unwrap_or(true),
            remote_images: file.remote_images,
            mermaid: file.mermaid,
            tasks: file.tasks,
            max_width: file.max_width,
            align: file.align,
            headings: file.headings,
            keys,
            names: key_names,
        })
    }

    /// The action a key press is bound to.
    pub fn action(&self, event: KeyEvent) -> Option<Action> {
        self.keys.get(&Key::of(event)).copied()
    }

    /// The keys bound to `action`, by name; none when the config gives it
    /// none.
    pub fn key_names(&self, action: Action) -> &[String] {
        self.names.get(&action).map_or(&[], Vec::as_slice)
    }
}

/// Where the config file is.
pub fn path() -> Option<PathBuf> {
    path_in(
        std::env::var_os("XDG_CONFIG_HOME"),
        std::env::var_os("HOME"),
    )
}

/// `path` for given values of `$XDG_CONFIG_HOME` and `$HOME`.
fn path_in(xdg_config_home: Option<OsString>, home: Option<OsString>) -> Option<PathBuf> {
    let base = match xdg_config_home {
        Some(dir) if !dir.is_empty() => PathBuf::from(dir),
        _ => PathBuf::from(home?).join(".config"),
    };
    Some(base.join("smd").join("config.toml"))
}

/// A colour written as `#rrggbb`.
fn parse_colour(s: &str) -> Option<Rgb> {
    let hex = s.strip_prefix('#')?;
    if hex.len() != 6 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let part = |i: usize| u8::from_str_radix(&hex[i..i + 2], 16).ok();
    Some((part(0)?, part(2)?, part(4)?))
}

/// `path` with a leading `~/` made the home folder.
fn expand_home(path: &str) -> PathBuf {
    match (path.strip_prefix("~/"), std::env::var_os("HOME")) {
        (Some(rest), Some(home)) => Path::new(&home).join(rest),
        _ => PathBuf::from(path),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fuzz;

    /// The action after `action` in `Action::ALL`. A new action does not
    /// compile here until it has an arm, and the test below fails until it
    /// is in both this chain and the list.
    fn after(action: Action) -> Option<Action> {
        use Action::*;
        match action {
            Quit => Some(Down),
            Down => Some(Up),
            Up => Some(HalfDown),
            HalfDown => Some(HalfUp),
            HalfUp => Some(PageDown),
            PageDown => Some(PageUp),
            PageUp => Some(Top),
            Top => Some(Bottom),
            Bottom => Some(NextLink),
            NextLink => Some(PrevLink),
            PrevLink => Some(Follow),
            Follow => Some(Toggle),
            Toggle => Some(Back),
            Back => Some(Forward),
            Forward => Some(Search),
            Search => Some(NextMatch),
            NextMatch => Some(PrevMatch),
            PrevMatch => Some(Reload),
            Reload => Some(Help),
            Help => None,
        }
    }

    #[test]
    fn all_lists_every_action_once() {
        let every: Vec<Action> = std::iter::successors(Some(Action::Quit), |&a| after(a))
            .take(Action::ALL.len() + 1)
            .collect();
        assert_eq!(Action::ALL.to_vec(), every);
    }

    fn press(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, modifiers)
    }

    #[test]
    fn the_defaults_are_the_usual_keys() {
        let c = Config::default();
        assert_eq!(c.mermaid, Renderer::Builtin);
        assert_eq!(c.tasks, Tasks::Toggle);
        let none = KeyModifiers::NONE;
        assert_eq!(
            c.action(press(KeyCode::Char('j'), none)),
            Some(Action::Down)
        );
        assert_eq!(
            c.action(press(KeyCode::Char('G'), KeyModifiers::SHIFT)),
            Some(Action::Bottom)
        );
        assert_eq!(
            c.action(press(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            Some(Action::Quit)
        );
        assert_eq!(
            c.action(press(KeyCode::BackTab, KeyModifiers::SHIFT)),
            Some(Action::PrevLink)
        );
        assert_eq!(c.action(press(KeyCode::Enter, none)), Some(Action::Follow));
        assert_eq!(c.action(press(KeyCode::Char('z'), none)), None);
        assert_eq!(c.web_links, WebLinks::Open);
        assert_eq!(c.home, None);
        assert_eq!(c.code_background, None);
        assert!(c.mouse);
        assert!(!c.remote_images);
        assert_eq!(c.max_width, None);
        assert_eq!(c.align, Align::Centre);
    }

    #[test]
    fn max_width_and_align_are_read() {
        let c = Config::from_str("max_width = 80\nalign = \"left\"").unwrap();
        assert_eq!(c.max_width, Some(80));
        assert_eq!(c.align, Align::Left);
        let c = Config::from_str("align = \"center\"").unwrap();
        assert_eq!(c.align, Align::Centre);
        assert!(Config::from_str("max_width = 0").is_err());
        assert!(Config::from_str("align = \"right\"").is_err());
    }

    #[test]
    fn the_help_key_gives_way_to_a_config_that_names_it() {
        let c = Config::from_str("[keys]\nquit = [\"?\"]").unwrap();
        let none = KeyModifiers::NONE;
        assert_eq!(
            c.action(press(KeyCode::Char('?'), none)),
            Some(Action::Quit)
        );
        assert!(c.key_names(Action::Help).is_empty());
        assert_eq!(Config::default().key_names(Action::Help), ["?"]);
    }

    #[test]
    fn a_key_named_twice_is_listed_once() {
        let c = Config::from_str("[keys]\ndown = [\"j\", \"j\"]\nback = [\"ctrl-o\", \"ctrl-O\"]")
            .unwrap();
        assert_eq!(c.key_names(Action::Down), ["j"]);
        assert_eq!(c.key_names(Action::Back), ["ctrl-o"]);
    }

    #[test]
    fn a_control_letter_matches_in_either_case() {
        let c = Config::default();
        let ctrl = KeyModifiers::CONTROL;
        let shift = KeyModifiers::SHIFT;
        // Some terminals send ctrl-c, and ctrl-shift-c, as an upper-case C.
        assert_eq!(
            c.action(press(KeyCode::Char('C'), ctrl)),
            Some(Action::Quit)
        );
        assert_eq!(
            c.action(press(KeyCode::Char('C'), ctrl | shift)),
            Some(Action::Quit)
        );
        // Without control, the case is the key.
        assert_eq!(
            c.action(press(KeyCode::Char('G'), shift)),
            Some(Action::Bottom)
        );
        assert_eq!(
            c.action(press(KeyCode::Char('g'), KeyModifiers::NONE)),
            Some(Action::Top)
        );
        assert_eq!(c.action(press(KeyCode::Char('G'), KeyModifiers::ALT)), None);
        // With alt as well.
        let c = Config::from_str("[keys]\nback = [\"ctrl-alt-x\"]\n").unwrap();
        let alt = KeyModifiers::ALT;
        assert_eq!(
            c.action(press(KeyCode::Char('X'), ctrl | alt)),
            Some(Action::Back)
        );
        assert_eq!(
            c.action(press(KeyCode::Char('x'), ctrl | alt)),
            Some(Action::Back)
        );
        assert_eq!(c.action(press(KeyCode::Char('X'), alt)), None);
    }

    #[test]
    fn naming_an_action_replaces_its_keys() {
        let c = Config::from_str(
            "home = \"/n/HOME.md\"\nweb_links = \"copy\"\ncode_background = \"#20242A\"\nmouse = false\nremote_images = true\nmermaid = \"mmdc\"\ntasks = \"read_only\"\n[keys]\nback = [\"h\", \"ctrl-o\"]\n",
        )
        .unwrap();
        let none = KeyModifiers::NONE;
        assert_eq!(
            c.action(press(KeyCode::Char('h'), none)),
            Some(Action::Back)
        );
        assert_eq!(
            c.action(press(KeyCode::Char('o'), KeyModifiers::CONTROL)),
            Some(Action::Back)
        );
        assert_eq!(c.action(press(KeyCode::Backspace, none)), None);
        assert_eq!(c.web_links, WebLinks::Copy);
        assert_eq!(c.home, Some(PathBuf::from("/n/HOME.md")));
        assert_eq!(c.code_background, Some((0x20, 0x24, 0x2a)));
        assert!(!c.mouse);
        assert!(c.remote_images);
        assert_eq!(c.mermaid, Renderer::Mmdc);
        assert_eq!(c.tasks, Tasks::ReadOnly);
    }

    #[test]
    fn a_config_that_took_a_search_key_keeps_it() {
        let c = Config::from_str("[keys]\nnext_link = [\"tab\", \"n\"]\n").unwrap();
        let none = KeyModifiers::NONE;
        assert_eq!(
            c.action(press(KeyCode::Char('n'), none)),
            Some(Action::NextLink)
        );
        assert_eq!(
            c.action(press(KeyCode::Char('N'), KeyModifiers::SHIFT)),
            Some(Action::PrevMatch)
        );
    }

    #[test]
    fn mistakes_are_errors() {
        for (text, wanted) in [
            ("[keys]\nback = [\"hyper-x\"]\n", "unknown key"),
            ("[keys]\nback = [\"j\"]\n", "set for both down and back"),
            ("[keys]\nfly = [\"x\"]\n", "fly"),
            ("[keys]\nnextlink = [\"x\"]\n", "one of quit, down, up"),
            ("colour = 1\n", "colour"),
            ("web_links = \"shout\"\n", "shout"),
            ("mermaid = \"chrome\"\n", "chrome"),
            ("tasks = \"maybe\"\n", "maybe"),
            ("code_background = \"grey\"\n", "grey"),
            ("code_background = \"#12345\"\n", "#12345"),
        ] {
            let err = Config::from_str(text).unwrap_err();
            assert!(err.contains(wanted), "{text}: {err}");
        }
    }

    #[test]
    fn headings_are_auto_unless_set() {
        assert_eq!(Config::default().headings, heading::Mode::Auto);
        let c = Config::from_str("headings = \"image\"\n").unwrap();
        assert_eq!(c.headings, heading::Mode::Image);
        let c = Config::from_str("headings = \"text\"\n").unwrap();
        assert_eq!(c.headings, heading::Mode::Text);
        let err = Config::from_str("headings = \"big\"\n").unwrap_err();
        assert!(err.contains("big"), "{err}");
    }

    fn key(code: KeyCode, ctrl: bool, alt: bool) -> Result<Key, String> {
        Ok(Key { code, ctrl, alt })
    }

    #[test]
    fn every_key_name_is_read() {
        for (name, code) in [
            ("enter", KeyCode::Enter),
            ("return", KeyCode::Enter),
            ("tab", KeyCode::Tab),
            ("shift-tab", KeyCode::BackTab),
            ("backtab", KeyCode::BackTab),
            ("backspace", KeyCode::Backspace),
            ("esc", KeyCode::Esc),
            ("escape", KeyCode::Esc),
            ("space", KeyCode::Char(' ')),
            ("up", KeyCode::Up),
            ("down", KeyCode::Down),
            ("left", KeyCode::Left),
            ("right", KeyCode::Right),
            ("home", KeyCode::Home),
            ("end", KeyCode::End),
            ("pageup", KeyCode::PageUp),
            ("pagedown", KeyCode::PageDown),
            ("delete", KeyCode::Delete),
            ("insert", KeyCode::Insert),
            ("f1", KeyCode::F(1)),
            ("f24", KeyCode::F(24)),
            ("PageDown", KeyCode::PageDown),
            ("F5", KeyCode::F(5)),
            ("f", KeyCode::Char('f')),
            ("j", KeyCode::Char('j')),
            ("G", KeyCode::Char('G')),
            ("?", KeyCode::Char('?')),
            ("-", KeyCode::Char('-')),
            ("é", KeyCode::Char('é')),
        ] {
            assert_eq!(Key::parse(name), key(code, false, false), "{name}");
        }
    }

    #[test]
    fn modifiers_come_before_the_key_in_any_order() {
        assert_eq!(Key::parse("ctrl-o"), key(KeyCode::Char('o'), true, false));
        // Control letters are kept in lower case, others as written.
        assert_eq!(Key::parse("ctrl-O"), key(KeyCode::Char('o'), true, false));
        assert_eq!(Key::parse("alt-O"), key(KeyCode::Char('O'), false, true));
        assert_eq!(Key::parse("alt-left"), key(KeyCode::Left, false, true));
        assert_eq!(
            Key::parse("ctrl-alt-x"),
            key(KeyCode::Char('x'), true, true)
        );
        assert_eq!(
            Key::parse("alt-ctrl-X"),
            key(KeyCode::Char('x'), true, true)
        );
        assert_eq!(Key::parse("ctrl-ctrl-f2"), key(KeyCode::F(2), true, false));
        assert_eq!(
            Key::parse("ctrl-shift-tab"),
            key(KeyCode::BackTab, true, false)
        );
        assert_eq!(Key::parse("ctrl--"), key(KeyCode::Char('-'), true, false));
    }

    #[test]
    fn an_unknown_key_is_named_in_the_error() {
        for name in [
            "", "ctrl-", "hyper-x", "f0", "f25", "fx", "f-1", "Ctrl-x", "shift-x",
        ] {
            assert_eq!(
                Key::parse(name),
                Err(format!("unknown key \"{name}\"")),
                "{name}"
            );
        }
    }

    fn os(s: &str) -> Option<OsString> {
        Some(OsString::from(s))
    }

    #[test]
    fn the_path_is_under_xdg_config_home_else_home() {
        let want = |p: &str| Some(PathBuf::from(p));
        assert_eq!(path_in(os("/x"), os("/h")), want("/x/smd/config.toml"));
        assert_eq!(path_in(None, os("/h")), want("/h/.config/smd/config.toml"));
        assert_eq!(
            path_in(os(""), os("/h")),
            want("/h/.config/smd/config.toml")
        );
        assert_eq!(path_in(os("/x"), None), want("/x/smd/config.toml"));
        assert_eq!(path_in(None, None), None);
        assert_eq!(path_in(os(""), None), None);
    }

    #[test]
    fn no_path_gives_the_defaults() {
        let c = Config::load_from(None, |_| panic!("nothing to read")).unwrap();
        assert!(c.mouse);
    }

    #[test]
    fn a_missing_file_gives_the_defaults() {
        let c = Config::load_from(Some("/c".into()), |_| {
            Err(std::io::ErrorKind::NotFound.into())
        })
        .unwrap();
        assert_eq!(c.home, None);
    }

    #[test]
    fn a_file_is_read_from_its_path() {
        let c = Config::load_from(Some("/c/config.toml".into()), |p| {
            assert_eq!(p, Path::new("/c/config.toml"));
            Ok("mouse = false\n".into())
        })
        .unwrap();
        assert!(!c.mouse);
    }

    #[test]
    fn a_mistake_or_an_unreadable_file_names_the_path() {
        let err = Config::load_from(Some("/c/config.toml".into()), |_| Ok("mouse = 1\n".into()))
            .unwrap_err();
        assert!(err.starts_with("/c/config.toml: "), "{err}");
        let err = Config::load_from(Some("/c/config.toml".into()), |_| {
            Err(std::io::ErrorKind::PermissionDenied.into())
        })
        .unwrap_err();
        assert!(err.starts_with("/c/config.toml: "), "{err}");
    }

    #[test]
    fn the_path_comes_from_the_environment() {
        let want = path_in(
            std::env::var_os("XDG_CONFIG_HOME"),
            std::env::var_os("HOME"),
        );
        assert_eq!(path(), want);
    }

    #[test]
    fn home_starts_from_the_home_folder() {
        let Some(home) = std::env::var_os("HOME") else {
            return;
        };
        assert_eq!(
            expand_home("~/notes/index.md"),
            Path::new(&home).join("notes/index.md")
        );
        // Only a leading "~/" is the home folder.
        assert_eq!(expand_home("notes/~/a.md"), PathBuf::from("notes/~/a.md"));
        assert_eq!(expand_home("~notes"), PathBuf::from("~notes"));
    }

    #[test]
    fn fuzz_config() {
        const KEYS: &[&str] = &[
            "j",
            "G",
            "enter",
            "ctrl-c",
            "ctrl-C",
            "alt-left",
            "shift-tab",
            "f1",
            "f12",
            "f0",
            "f999",
            "space",
            "ctrl-",
            "alt-ctrl-",
            "ctrl-alt-x",
            "-",
            "",
            " ",
            "日",
            "👩\u{200d}👧",
            "e\u{301}",
            "\\u0000",
            "pagedown",
            "Esc",
            "ctrl--",
        ];
        const LINES: &[&str] = &[
            "home = \"~/a.md\"",
            "home = \"~\"",
            "web_links = \"open\"",
            "web_links = 1",
            "code_background = \"#20242a\"",
            "code_background = \"#日本\"",
            "code_background = \"#+12345\"",
            "max_width = 0",
            "max_width = 65535",
            "max_width = 65536",
            "align = \"left\"",
            "headings = \"text\"",
            "tasks = \"toggle\"",
            "mouse = false",
            "remote_images = false",
            "mermaid = \"builtin\"",
            "[keys]",
            "[keys]",
            "[[keys]]",
            "x",
            "# c",
        ];
        let config = |rng: &mut fuzz::Rng| {
            let mut text = String::new();
            for _ in 0..rng.below(5) {
                text.push_str(rng.pick(LINES));
                text.push('\n');
            }
            text.push_str("[keys]\n");
            for _ in 0..rng.below(5) {
                let action = Action::ALL[rng.below(Action::ALL.len())].name();
                let names: Vec<String> = (0..rng.below(4))
                    .map(|_| format!("\"{}\"", rng.pick(KEYS)))
                    .collect();
                text.push_str(&format!("{action} = [{}]\n", names.join(", ")));
            }
            if rng.one_in(3) {
                fuzz::damage(rng, &mut text);
            }
            text
        };
        fuzz::run(1000, config, |_, text| {
            for part in text.split(['"', '\n']) {
                let _ = Key::parse(part);
                parse_colour(part);
            }
            let Ok(config) = Config::from_str(text) else {
                return;
            };
            for action in Action::ALL {
                for name in config.key_names(action) {
                    let key = Key::parse(name).expect("a key that was taken");
                    assert_eq!(config.keys.get(&key), Some(&action), "{name}");
                }
            }
            crate::doc::parse(&crate::help::page(&config));
        });
    }
}
