//! Menu bar (macOS) / system tray (Windows) icon: installed apps with their
//! expiry, refresh one or all, background status, open the window, start at
//! login, quit.
//!
//! The menu keeps the same items and changes their text / enabled state in
//! place, so a menu that is open while a refresh starts or ends updates live.
//! It is rebuilt only when the set of apps changes. While anything refreshes,
//! the icon spins.

use std::time::{Duration, Instant};

use image::RgbaImage;
use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem, Submenu};
use tray_icon::{Icon, TrayIcon, TrayIconBuilder};

/// What a menu click asks the app to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrayCmd {
    Open,
    RefreshAll,
    Refresh(String),
    Rebuild(String),
    RunCheck,
    ToggleLogin,
    Quit,
}

impl TrayCmd {
    fn from_id(id: &str) -> Option<Self> {
        Some(match id {
            "open" => TrayCmd::Open,
            "refresh-all" => TrayCmd::RefreshAll,
            "check" => TrayCmd::RunCheck,
            "login" => TrayCmd::ToggleLogin,
            "quit" => TrayCmd::Quit,
            _ => {
                if let Some(n) = id.strip_prefix("refresh:") {
                    TrayCmd::Refresh(n.into())
                } else if let Some(n) = id.strip_prefix("rebuild:") {
                    TrayCmd::Rebuild(n.into())
                } else if id.starts_with("show:") {
                    TrayCmd::Open
                } else {
                    return None;
                }
            }
        })
    }
}

/// Route menu clicks to `f` (called on the UI thread).
pub fn on_command(f: impl Fn(TrayCmd) + Send + Sync + 'static) {
    MenuEvent::set_event_handler(Some(move |e: MenuEvent| {
        if let Some(cmd) = TrayCmd::from_id(e.id().as_ref()) {
            f(cmd);
        }
    }));
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppLine {
    pub name: String,
    /// e.g. "6d 23h left", "expires in 20h", "expired 2d ago", "not installed".
    pub status: String,
    /// ✓ fine, ⚠ inside the refresh window, ✗ expired / failed, ↻ refreshing.
    pub mark: &'static str,
    pub enabled: bool,
    pub can_rebuild: bool,
}

/// Everything the menu shows.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TrayView {
    pub device: String,
    pub apps: Vec<AppLine>,
    /// Some(text) while any refresh runs ("Refreshing my-app — xcodebuild…").
    pub busy: Option<String>,
    pub background: String,
    pub background_on: bool,
    pub login: bool,
    /// macOS menu-bar title next to the icon, e.g. "⚠ 20h"; empty = none.
    pub title: String,
    pub tooltip: String,
}

/// Handles to the items whose text / state change.
struct Items {
    /// App names + rebuild ability: when this changes, rebuild the menu.
    shape: Vec<(String, bool)>,
    device: MenuItem,
    status: MenuItem,
    apps: Vec<(Submenu, MenuItem, Option<MenuItem>)>,
    refresh_all: MenuItem,
    background: MenuItem,
    check: MenuItem,
    login: CheckMenuItem,
}

pub struct Tray {
    icon: TrayIcon,
    items: Option<Items>,
    shown: Option<TrayView>,
    template: bool,
    still: Icon,
    frames: Vec<Icon>,
    frame: usize,
    last_frame: Instant,
    spinning: bool,
}

/// One turn of the spinner.
const FRAMES: usize = 12;
const FRAME_TIME: Duration = Duration::from_millis(100);

fn base_image() -> Option<(RgbaImage, bool)> {
    // macOS: monochrome template, tinted by the system for light/dark bars.
    // Windows/Linux: the colour app icon, scaled to tray size.
    let (bytes, template): (&[u8], bool) = if cfg!(target_os = "macos") {
        (include_bytes!("../icons/tray.png"), true)
    } else {
        (include_bytes!("../icons/icon.png"), false)
    };
    let img = image::load_from_memory(bytes).ok()?.into_rgba8();
    let img = if template {
        img
    } else {
        image::imageops::resize(&img, 32, 32, image::imageops::FilterType::Lanczos3)
    };
    Some((img, template))
}

/// Rotate clockwise by `degrees` around the centre (bilinear, same size).
fn rotate(src: &RgbaImage, degrees: f32) -> RgbaImage {
    let (w, h) = src.dimensions();
    let (cx, cy) = (w as f32 / 2.0, h as f32 / 2.0);
    let (sin, cos) = (-degrees.to_radians()).sin_cos();
    let mut out = RgbaImage::new(w, h);
    for y in 0..h {
        for x in 0..w {
            // Inverse-map the destination pixel centre into the source.
            let (dx, dy) = (x as f32 + 0.5 - cx, y as f32 + 0.5 - cy);
            let sx = dx * cos - dy * sin + cx - 0.5;
            let sy = dx * sin + dy * cos + cy - 0.5;
            let (x0, y0) = (sx.floor(), sy.floor());
            let (fx, fy) = (sx - x0, sy - y0);
            let mut acc = [0f32; 4];
            for (ox, oy, wgt) in [
                (0, 0, (1.0 - fx) * (1.0 - fy)),
                (1, 0, fx * (1.0 - fy)),
                (0, 1, (1.0 - fx) * fy),
                (1, 1, fx * fy),
            ] {
                let (px, py) = (x0 as i64 + ox, y0 as i64 + oy);
                if px < 0 || py < 0 || px >= w as i64 || py >= h as i64 {
                    continue;
                }
                let p = src.get_pixel(px as u32, py as u32).0;
                for c in 0..4 {
                    acc[c] += p[c] as f32 * wgt;
                }
            }
            out.put_pixel(x, y, image::Rgba(acc.map(|v| v.round().clamp(0.0, 255.0) as u8)));
        }
    }
    out
}

fn to_icon(img: &RgbaImage) -> Option<Icon> {
    let (w, h) = img.dimensions();
    Icon::from_rgba(img.as_raw().clone(), w, h).ok()
}

impl Tray {
    pub fn new() -> Result<Self, String> {
        let (img, template) = base_image().ok_or("couldn't load the tray icon")?;
        let still = to_icon(&img).ok_or("bad tray icon")?;
        let frames: Vec<Icon> = (0..FRAMES)
            .filter_map(|i| to_icon(&rotate(&img, i as f32 * 360.0 / FRAMES as f32)))
            .collect();
        let icon = TrayIconBuilder::new()
            .with_icon(still.clone())
            .with_icon_as_template(template)
            .with_tooltip("iOS App Refresher")
            .with_menu(Box::new(Menu::new()))
            .build()
            .map_err(|e| e.to_string())?;
        Ok(Self {
            icon,
            items: None,
            shown: None,
            template,
            still,
            frames,
            frame: 0,
            last_frame: Instant::now(),
            spinning: false,
        })
    }

    /// Bring the menu and icon up to date. Returns true while the icon is
    /// animating (the caller should call again in ~100 ms).
    pub fn update(&mut self, view: &TrayView) -> bool {
        self.animate(view.busy.is_some());
        if self.shown.as_ref() != Some(view) {
            let shape: Vec<(String, bool)> = view.apps.iter().map(|a| (a.name.clone(), a.can_rebuild)).collect();
            if self.items.as_ref().is_none_or(|i| i.shape != shape)
                && let Ok((menu, items)) = build_menu(view, shape)
            {
                self.icon.set_menu(Some(Box::new(menu)));
                self.items = Some(items);
            }
            if let Some(items) = &self.items {
                apply(items, view);
            }
            if cfg!(target_os = "macos") {
                self.icon
                    .set_title(if view.title.is_empty() { None } else { Some(view.title.as_str()) });
            }
            let _ = self.icon.set_tooltip(Some(view.tooltip.as_str()));
            self.shown = Some(view.clone());
        }
        self.spinning
    }

    fn animate(&mut self, busy: bool) {
        if busy && !self.frames.is_empty() {
            if !self.spinning || self.last_frame.elapsed() >= FRAME_TIME {
                self.frame = (self.frame + 1) % self.frames.len();
                self.set_icon(self.frames[self.frame].clone());
                self.last_frame = Instant::now();
                self.spinning = true;
            }
        } else if self.spinning {
            self.set_icon(self.still.clone());
            self.spinning = false;
            self.frame = 0;
        }
    }

    fn set_icon(&self, icon: Icon) {
        if cfg!(target_os = "macos") {
            let _ = self.icon.set_icon_with_as_template(Some(icon), self.template);
        } else {
            let _ = self.icon.set_icon(Some(icon));
        }
    }
}

fn label(text: impl AsRef<str>) -> MenuItem {
    MenuItem::new(text, false, None)
}

fn app_title(a: &AppLine) -> String {
    format!("{} {} — {}{}", a.mark, a.name, a.status, if a.enabled { "" } else { " (disabled)" })
}

fn status_text(v: &TrayView) -> String {
    match &v.busy {
        Some(b) => format!("↻ {b}"),
        None => "Idle — nothing refreshing".into(),
    }
}

fn build_menu(v: &TrayView, shape: Vec<(String, bool)>) -> tray_icon::menu::Result<(Menu, Items)> {
    let menu = Menu::new();
    menu.append(&label("iOS App Refresher"))?;
    let device = label(&v.device);
    menu.append(&device)?;
    let status = label(status_text(v));
    menu.append(&status)?;
    menu.append(&PredefinedMenuItem::separator())?;

    if v.apps.is_empty() {
        menu.append(&label("No apps yet — open the app to add one"))?;
    }
    let mut apps = vec![];
    for a in &v.apps {
        let sub = Submenu::new(app_title(a), true);
        let refresh = MenuItem::with_id(format!("refresh:{}", a.name), "Refresh now", false, None);
        sub.append(&refresh)?;
        let rebuild = if a.can_rebuild {
            let item = MenuItem::with_id(format!("rebuild:{}", a.name), "Rebuild from scratch", false, None);
            sub.append(&item)?;
            Some(item)
        } else {
            None
        };
        sub.append(&PredefinedMenuItem::separator())?;
        sub.append(&MenuItem::with_id(format!("show:{}", a.name), "Show in app", true, None))?;
        menu.append(&sub)?;
        apps.push((sub, refresh, rebuild));
    }
    let refresh_all = MenuItem::with_id("refresh-all", "Refresh all apps", false, None);
    menu.append(&refresh_all)?;

    menu.append(&PredefinedMenuItem::separator())?;
    let background = label(&v.background);
    menu.append(&background)?;
    let check = MenuItem::with_id("check", "Run background check now", false, None);
    menu.append(&check)?;

    menu.append(&PredefinedMenuItem::separator())?;
    menu.append(&MenuItem::with_id("open", "Open iOS App Refresher", true, None))?;
    let login = CheckMenuItem::with_id("login", "Start at login", true, v.login, None);
    menu.append(&login)?;
    menu.append(&MenuItem::with_id("quit", "Quit", true, None))?;
    Ok((
        menu,
        Items {
            shape,
            device,
            status,
            apps,
            refresh_all,
            background,
            check,
            login,
        },
    ))
}

/// Push text / enabled / checked state into the existing items.
fn apply(items: &Items, v: &TrayView) {
    let idle = v.busy.is_none();
    items.device.set_text(&v.device);
    items.status.set_text(status_text(v));
    for ((sub, refresh, rebuild), a) in items.apps.iter().zip(&v.apps) {
        sub.set_text(app_title(a));
        refresh.set_enabled(idle && a.enabled);
        refresh.set_text(if idle {
            "Refresh now"
        } else {
            "Refresh now (busy — one app at a time)"
        });
        if let Some(r) = rebuild {
            r.set_enabled(idle && a.enabled);
        }
    }
    items.refresh_all.set_enabled(idle && !v.apps.is_empty());
    items
        .refresh_all
        .set_text(if idle { "Refresh all apps" } else { "Refresh all apps (busy)" });
    items.background.set_text(&v.background);
    items.check.set_enabled(idle && v.background_on);
    items.login.set_checked(v.login);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_round_trip() {
        assert_eq!(TrayCmd::from_id("refresh:my-app"), Some(TrayCmd::Refresh("my-app".into())));
        assert_eq!(TrayCmd::from_id("rebuild:x"), Some(TrayCmd::Rebuild("x".into())));
        assert_eq!(TrayCmd::from_id("show:x"), Some(TrayCmd::Open));
        assert_eq!(TrayCmd::from_id("quit"), Some(TrayCmd::Quit));
        assert_eq!(TrayCmd::from_id("bogus"), None);
    }

    /// `IOS_REFRESHER_FRAMES=out.png cargo test -p refresher-app -- --ignored dump_frames`
    /// writes the spinner frames side by side (on white) for a visual check.
    #[test]
    #[ignore]
    fn dump_frames() {
        let Some(out) = std::env::var_os("IOS_REFRESHER_FRAMES") else {
            return;
        };
        let (img, _) = base_image().unwrap();
        let (w, h) = img.dimensions();
        let mut strip = RgbaImage::from_pixel(w * FRAMES as u32, h, image::Rgba([255, 255, 255, 255]));
        for i in 0..FRAMES {
            let f = rotate(&img, i as f32 * 360.0 / FRAMES as f32);
            image::imageops::overlay(&mut strip, &f, (i as u32 * w) as i64, 0);
        }
        strip.save(out).unwrap();
    }

    #[test]
    fn rotation_keeps_size_and_turns_the_image() {
        let (img, _) = base_image().unwrap();
        let r0 = rotate(&img, 0.0);
        let r90 = rotate(&img, 90.0);
        assert_eq!(r0.dimensions(), img.dimensions());
        // 0° is (nearly) identity; 90° moves pixels.
        let diff = |a: &RgbaImage, b: &RgbaImage| a.pixels().zip(b.pixels()).filter(|(p, q)| p.0[3].abs_diff(q.0[3]) > 40).count();
        assert!(diff(&img, &r0) < 4, "identity drifted");
        assert!(diff(&img, &r90) > 20, "90° didn't rotate");
    }
}
