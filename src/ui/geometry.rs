//! Where elements are on the desktop, as pure functions.
//!
//! What AT-SPI gives for a GTK 4 element is a rectangle relative to its top-level window;
//! screen coordinates are always (0, 0) on Wayland. Measured with the fixture app and
//! with GNOME Text Editor, on GNOME 50:
//!
//! - For an element inside the window, the origin is the window's *frame* rectangle (the
//!   window without its client-side shadow), which is `frame` in the Shell's window list.
//! - A popover is another surface, which the Shell lists as a window of its own, without
//!   title and app id. The rectangles of everything inside a popover are relative to the
//!   *buffer* rectangle of the top-level window (shadow included) instead. So a popover is
//!   recognised by its root having exactly the rectangle of such a surface, and then its
//!   descendants are placed with the buffer origin.
//! - GTK also reports elements that are mapped but clipped, such as the rows of a list
//!   scrolled out of view, as showing. Their rectangles are cut by the scroll pane that
//!   clips them, and by the window.
//! - The rectangle of a widget includes its CSS margin and shadow, so it is a few pixels
//!   larger than what is drawn. The centre is the same.

use super::roles::Role;
use crate::capture::Rect;
use crate::mutter::Monitor;
use crate::shell::{Window, window_at};

/// A top-level window of an application, as the accessibility tree describes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccWindow {
    pub title: String,
    /// Width and height, from its extents.
    pub size: Option<(i32, i32)>,
}

/// Which Shell window an accessible window is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WindowMatch {
    One(u64),
    /// Windows of one app that cannot be told apart: the same title and the same size.
    Ambiguous(Vec<u64>),
    None,
}

/// Matches an accessible window to the windows of its application (pass only those of its
/// pid). The title decides; with several windows of one title the size does. If that is not
/// enough the answer is [`WindowMatch::Ambiguous`]: a guess would put clicks into the wrong
/// window.
pub fn match_window(acc: &AccWindow, shell: &[&Window]) -> WindowMatch {
    let same_title: Vec<&Window> = shell
        .iter()
        .copied()
        .filter(|w| w.title == acc.title)
        .collect();
    match same_title.as_slice() {
        [] => WindowMatch::None,
        [one] => WindowMatch::One(one.id),
        several => {
            let by_size: Vec<&Window> = match acc.size {
                Some((w, h)) => several
                    .iter()
                    .copied()
                    .filter(|s| s.frame[2] == w && s.frame[3] == h)
                    .collect(),
                None => Vec::new(),
            };
            match by_size.as_slice() {
                [one] => WindowMatch::One(one.id),
                [] => WindowMatch::Ambiguous(several.iter().map(|w| w.id).collect()),
                same_size => WindowMatch::Ambiguous(same_size.iter().map(|w| w.id).collect()),
            }
        }
    }
}

/// Whether a Shell window is a popup surface (a menu, a popover, a tooltip): the Shell
/// lists those with neither title nor app id.
pub fn is_popup(window: &Window) -> bool {
    window.title.is_empty() && window.app_id.is_empty()
}

/// The buffer rectangles of `popups`, relative to the buffer origin of `top`. These are
/// the rectangles that the root of a popover has in the accessibility tree.
pub fn popup_rects(top: &Window, popups: &[&Window]) -> Vec<Rect> {
    popups
        .iter()
        .map(|p| {
            Rect::new(
                p.buffer[0] - top.buffer[0],
                p.buffer[1] - top.buffer[1],
                p.buffer[2],
                p.buffer[3],
            )
        })
        .collect()
}

/// Where the clipping and the popover status of an element's parent leave its children.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Frame {
    /// What the children are cut by, relative to the origin that applies to them.
    pub clip: Option<Rect>,
    /// Index into the popups of the root, when inside a popover.
    pub popup: Option<usize>,
}

/// What a step down the tree tells about one element.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Placed {
    /// For the element's children.
    pub frame: Frame,
    pub popup: Option<usize>,
    /// The part of its rectangle that can be seen. `None` if it has no rectangle.
    pub visible: Option<Rect>,
    /// Nothing of it can be seen: cut away, or empty.
    pub hidden: bool,
}

/// Roles whose children are cut at their edge. A top-level window cuts what sticks out
/// of it, a scroll pane what scrolled out of view.
fn clips(role: Role) -> bool {
    role.is_window() || matches!(role.name(), "scroll pane" | "viewport")
}

/// Works out one element from its parent's [`Frame`], its role and its rectangle (relative
/// to its top-level window, or to the buffer origin inside a popover). `popups` are the
/// popup rectangles of [`popup_rects`]. The first step of a root passes `Frame::default()`.
pub fn place(parent: Frame, role: Role, rect: Option<Rect>, popups: &[Rect]) -> Placed {
    let mut frame = parent;
    let mut popup = parent.popup;
    if popup.is_none()
        && let Some(rect) = rect
        && let Some(found) = popups.iter().position(|p| *p == rect)
    {
        // The root of a popover. Nothing outside it cuts it.
        popup = Some(found);
        frame = Frame { clip: None, popup };
    }
    let Some(rect) = rect else {
        return Placed {
            frame,
            popup,
            visible: None,
            hidden: false,
        };
    };
    let visible = match frame.clip {
        Some(clip) => rect.intersect(&clip),
        None => (!rect.is_empty()).then_some(rect),
    };
    let Some(visible) = visible else {
        // Everything below is cut away as well.
        return Placed {
            frame: Frame {
                clip: Some(Rect::new(rect.x, rect.y, 0, 0)),
                popup,
            },
            popup,
            visible: None,
            hidden: true,
        };
    };
    let clip = if clips(role) || frame.popup.is_some() && parent.popup.is_none() {
        Some(visible)
    } else {
        frame.clip
    };
    Placed {
        frame: Frame { clip, popup },
        popup,
        visible: Some(visible),
        hidden: false,
    }
}

pub fn offset(rect: Rect, origin: (i32, i32)) -> Rect {
    Rect::new(
        rect.x + origin.0,
        rect.y + origin.1,
        rect.width,
        rect.height,
    )
}

/// The middle of a rectangle, rounded down.
pub fn centre(rect: Rect) -> (i32, i32) {
    (rect.x + rect.width / 2, rect.y + rect.height / 2)
}

pub fn contains(rect: Rect, (x, y): (i32, i32)) -> bool {
    x >= rect.x && y >= rect.y && x < rect.x + rect.width && y < rect.y + rect.height
}

/// Why a position is not known.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unknown {
    /// The app has no accessible window that matches a Shell window.
    NoWindow,
    /// Several Shell windows look the same; see [`WindowMatch::Ambiguous`].
    AmbiguousWindow,
    /// The element has no rectangle, or an empty one.
    NoGeometry,
    /// A popup covers the element and could not be matched to part of the tree.
    Popup,
}

impl Unknown {
    pub fn reason(self) -> &'static str {
        match self {
            Self::NoWindow => "no_window",
            Self::AmbiguousWindow => "ambiguous_window",
            Self::NoGeometry => "no_geometry",
            Self::Popup => "popup",
        }
    }

    pub fn explanation(self) -> &'static str {
        match self {
            Self::NoWindow => {
                "its window could not be matched to a window of the desktop (no window of its app has this title)"
            }
            Self::AmbiguousWindow => {
                "its app has several windows with the same title and size, so it is unknown which one it is in"
            }
            Self::NoGeometry => "the app reports no position for it",
            Self::Popup => {
                "a popup covers its place and the popup could not be matched, so its position is not certain"
            }
        }
    }
}

/// Everything the click on an element depends on.
#[derive(Debug, Clone, PartialEq)]
pub struct Target<'a> {
    pub showing: bool,
    /// The visible rectangle on the desktop, or why there is none.
    pub rect: Result<Rect, Unknown>,
    /// The Shell window that shows it: the top-level window, or the popup.
    pub surface: Option<u64>,
    pub windows: &'a [Window],
    pub monitors: &'a [Monitor],
}

/// The point to click on an element, or what is wrong with it.
pub fn click_point(target: &Target) -> Result<(i32, i32), String> {
    if !target.showing {
        return Err("it is not showing".into());
    }
    let rect = target.rect.map_err(|why| why.explanation().to_owned())?;
    let point = centre(rect);
    let (x, y) = (f64::from(point.0), f64::from(point.1));
    if !target.monitors.iter().any(|m| m.contains(x, y)) {
        return Err(format!(
            "its centre ({}, {}) is outside every monitor",
            point.0, point.1
        ));
    }
    match window_at(target.windows, point.0, point.1) {
        Some(top) if Some(top.id) == target.surface => Ok(point),
        Some(top) => Err(format!(
            "its centre ({}, {}) is covered by window {} {:?}",
            point.0, point.1, top.id, top.title
        )),
        None => Err(format!(
            "no window is at its centre ({}, {})",
            point.0, point.1
        )),
    }
}

/// Whether two window lists put the given windows in the same places. Used to notice that
/// a window moved between the lookup of an element and its click.
pub fn same_places(before: &[Window], after: &[Window], ids: &[u64]) -> bool {
    ids.iter().all(|id| {
        let find = |list: &'_ [Window]| {
            list.iter()
                .find(|w| w.id == *id)
                .map(|w| (w.frame, w.buffer))
        };
        find(before) == find(after)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn window(id: u64, title: &str, app_id: &str, frame: [i32; 4], buffer: [i32; 4]) -> Window {
        Window {
            id,
            title: title.into(),
            app_id: app_id.into(),
            pid: 7,
            focused: false,
            monitor: 0,
            frame,
            buffer,
        }
    }

    fn plain(id: u64, title: &str, size: (i32, i32)) -> Window {
        window(
            id,
            title,
            "app",
            [10, 10, size.0, size.1],
            [0, 0, size.0 + 20, size.1 + 20],
        )
    }

    fn acc(title: &str, size: Option<(i32, i32)>) -> AccWindow {
        AccWindow {
            title: title.into(),
            size,
        }
    }

    #[test]
    fn a_window_is_matched_by_its_title() {
        let (a, b) = (plain(1, "A", (100, 50)), plain(2, "B", (100, 50)));
        let all = [&a, &b];
        assert_eq!(match_window(&acc("B", None), &all), WindowMatch::One(2));
        assert_eq!(match_window(&acc("C", None), &all), WindowMatch::None);
        assert_eq!(match_window(&acc("A", None), &[]), WindowMatch::None);
        // Titles are compared as they are: "a" is not "A".
        assert_eq!(match_window(&acc("a", None), &all), WindowMatch::None);
    }

    #[test]
    fn windows_with_one_title_are_told_apart_by_size_and_never_guessed() {
        let (a, b) = (plain(1, "Doc", (100, 50)), plain(2, "Doc", (200, 80)));
        let all = [&a, &b];
        assert_eq!(
            match_window(&acc("Doc", Some((200, 80))), &all),
            WindowMatch::One(2)
        );
        assert_eq!(
            match_window(&acc("Doc", Some((100, 50))), &all),
            WindowMatch::One(1)
        );
        // No window of this size: the size says nothing.
        assert_eq!(
            match_window(&acc("Doc", Some((1, 1))), &all),
            WindowMatch::Ambiguous(vec![1, 2])
        );
        assert_eq!(
            match_window(&acc("Doc", None), &all),
            WindowMatch::Ambiguous(vec![1, 2])
        );
        let c = plain(3, "Doc", (100, 50));
        let same = [&a, &b, &c];
        assert_eq!(
            match_window(&acc("Doc", Some((100, 50))), &same),
            WindowMatch::Ambiguous(vec![1, 3])
        );
    }

    #[test]
    fn popups_have_no_title_and_no_app_id() {
        assert!(is_popup(&window(1, "", "", [0; 4], [0; 4])));
        assert!(!is_popup(&window(1, "T", "", [0; 4], [0; 4])));
        assert!(!is_popup(&window(1, "", "a", [0; 4], [0; 4])));
    }

    #[test]
    fn popup_rectangles_are_relative_to_the_buffer_of_the_window() {
        // The numbers of a GTK 4 popover menu in the fixture, as measured.
        let top = window(1, "T", "a", [320, 135, 640, 563], [306, 123, 668, 592]);
        let menu = window(2, "", "", [308, 690, 123, 84], [305, 688, 129, 90]);
        assert_eq!(popup_rects(&top, &[&menu]), [Rect::new(-1, 565, 129, 90)]);
    }

    const WINDOW: Rect = Rect {
        x: 0,
        y: 0,
        width: 640,
        height: 480,
    };

    fn root() -> Frame {
        place(
            Frame::default(),
            Role::parse("frame").unwrap(),
            Some(WINDOW),
            &[],
        )
        .frame
    }

    #[test]
    fn a_window_cuts_what_sticks_out_of_it() {
        let label = Role::parse("label").unwrap();
        let inside = place(root(), label, Some(Rect::new(8, 47, 624, 18)), &[]);
        assert_eq!(inside.visible, Some(Rect::new(8, 47, 624, 18)));
        assert!(!inside.hidden);
        let partly = place(root(), label, Some(Rect::new(-1, 460, 702, 40)), &[]);
        assert_eq!(partly.visible, Some(Rect::new(0, 460, 640, 20)));
        let outside = place(root(), label, Some(Rect::new(8, 900, 100, 20)), &[]);
        assert!(outside.hidden && outside.visible.is_none());
        let empty = place(root(), label, Some(Rect::new(8, 40, 700, 0)), &[]);
        assert!(empty.hidden);
    }

    #[test]
    fn rows_scrolled_out_of_a_scroll_pane_are_hidden_with_everything_below_them() {
        let pane = place(
            root(),
            Role::parse("scroll pane").unwrap(),
            Some(Rect::new(8, 372, 624, 100)),
            &[],
        );
        let item = Role::parse("list item").unwrap();
        let shown = place(pane.frame, item, Some(Rect::new(8, 460, 624, 22)), &[]);
        assert_eq!(
            shown.visible,
            Some(Rect::new(8, 460, 624, 12)),
            "cut by the pane"
        );
        let gone = place(pane.frame, item, Some(Rect::new(8, 592, 624, 22)), &[]);
        assert!(gone.hidden);
        // Its label is inside the row's rectangle, but the row is not visible.
        let label = place(
            gone.frame,
            Role::parse("label").unwrap(),
            Some(Rect::new(8, 592, 620, 18)),
            &[],
        );
        assert!(label.hidden);
        // Something that is not a clipping role does not cut its children.
        let plain_parent = place(
            root(),
            Role::parse("panel").unwrap(),
            Some(Rect::new(8, 100, 50, 50)),
            &[],
        );
        let child = place(
            plain_parent.frame,
            Role::parse("label").unwrap(),
            Some(Rect::new(8, 100, 400, 20)),
            &[],
        );
        assert_eq!(child.visible, Some(Rect::new(8, 100, 400, 20)));
    }

    #[test]
    fn elements_without_a_rectangle_are_not_hidden() {
        let placed = place(root(), Role::parse("application").unwrap(), None, &[]);
        assert!(!placed.hidden && placed.visible.is_none());
        assert_eq!(placed.frame, root());
    }

    #[test]
    fn a_popover_root_is_found_by_its_rectangle_and_is_not_cut_by_the_window() {
        let popups = [Rect::new(82, 565, 161, 70)];
        let panel = Role::parse("panel").unwrap();
        // Below the window's bottom edge: a normal element there would be cut away.
        let normal = place(root(), panel, Some(Rect::new(82, 565, 160, 70)), &popups);
        assert!(normal.hidden && normal.popup.is_none());
        let found = place(root(), panel, Some(popups[0]), &popups);
        assert_eq!(found.popup, Some(0));
        assert_eq!(found.visible, Some(popups[0]));
        let button = place(
            found.frame,
            Role::parse("button").unwrap(),
            Some(Rect::new(85, 579, 137, 34)),
            &popups,
        );
        assert_eq!(button.popup, Some(0));
        assert_eq!(button.visible, Some(Rect::new(85, 579, 137, 34)));
        // A scroll pane inside still cuts.
        let pane = place(
            found.frame,
            Role::parse("scroll pane").unwrap(),
            Some(Rect::new(86, 580, 100, 20)),
            &popups,
        );
        let row = place(
            pane.frame,
            panel,
            Some(Rect::new(86, 590, 100, 40)),
            &popups,
        );
        assert_eq!(row.visible, Some(Rect::new(86, 590, 100, 10)));
    }

    #[test]
    fn rectangles_move_to_the_desktop_and_have_a_centre() {
        let r = offset(Rect::new(8, 73, 624, 34), (320, 135));
        assert_eq!(r, Rect::new(328, 208, 624, 34));
        assert_eq!(centre(r), (640, 225));
        assert_eq!(centre(Rect::new(0, 0, 5, 5)), (2, 2));
        assert!(contains(r, (328, 208)) && !contains(r, (952, 208)));
    }

    fn monitor() -> Monitor {
        Monitor {
            connector: "Meta-0".into(),
            x: 0,
            y: 0,
            width: 1280,
            height: 800,
            scale: 1.0,
            primary: true,
            stream_scale: 1.0,
        }
    }

    fn target<'a>(
        rect: Result<Rect, Unknown>,
        windows: &'a [Window],
        monitors: &'a [Monitor],
    ) -> Target<'a> {
        Target {
            showing: true,
            rect,
            surface: Some(1),
            windows,
            monitors,
        }
    }

    #[test]
    fn a_click_point_must_be_showing_on_a_monitor_and_not_covered() {
        let monitors = [monitor()];
        let below = window(1, "T", "a", [100, 100, 400, 300], [100, 100, 400, 300]);
        let above = window(2, "U", "a", [300, 100, 400, 300], [300, 100, 400, 300]);
        let rect = Rect::new(150, 150, 100, 40);

        let alone = [below.clone()];
        let t = target(Ok(rect), &alone, &monitors);
        assert_eq!(click_point(&t), Ok((200, 170)));

        let mut hidden = t.clone();
        hidden.showing = false;
        assert!(click_point(&hidden).unwrap_err().contains("not showing"));

        let both = [below.clone(), above.clone()];
        let covered = target(Ok(Rect::new(300, 150, 100, 40)), &both, &monitors);
        let why = click_point(&covered).unwrap_err();
        assert!(why.contains("covered by window 2"), "{why}");

        let off = target(Ok(Rect::new(1400, 150, 100, 40)), &alone, &monitors);
        assert!(
            click_point(&off)
                .unwrap_err()
                .contains("outside every monitor")
        );

        let nowhere = target(Ok(Rect::new(1000, 600, 100, 40)), &alone, &monitors);
        assert!(click_point(&nowhere).unwrap_err().contains("no window"));

        for unknown in [
            Unknown::NoWindow,
            Unknown::AmbiguousWindow,
            Unknown::NoGeometry,
            Unknown::Popup,
        ] {
            let t = target(Err(unknown), &alone, &monitors);
            assert_eq!(click_point(&t).unwrap_err(), unknown.explanation());
            assert!(!unknown.reason().is_empty());
        }
    }

    #[test]
    fn a_popup_on_top_is_the_surface_of_its_elements() {
        let monitors = [monitor()];
        let top = window(1, "T", "a", [100, 100, 400, 300], [100, 100, 400, 300]);
        let popup = window(3, "", "", [200, 200, 100, 100], [200, 200, 100, 100]);
        let windows = [top, popup];
        let mut t = target(Ok(Rect::new(220, 220, 40, 20)), &windows, &monitors);
        assert!(click_point(&t).unwrap_err().contains("covered by window 3"));
        t.surface = Some(3);
        assert_eq!(click_point(&t), Ok((240, 230)));
    }

    #[test]
    fn a_move_of_a_window_is_noticed() {
        let a = window(1, "T", "a", [0, 0, 10, 10], [0, 0, 10, 10]);
        let mut moved = a.clone();
        moved.frame[0] = 5;
        let other = window(2, "U", "a", [50, 50, 10, 10], [50, 50, 10, 10]);
        let before = [a.clone(), other.clone()];
        let after = [moved, other];
        assert!(same_places(&before, &before, &[1, 2]));
        assert!(!same_places(&before, &after, &[1]));
        assert!(same_places(&before, &after, &[2]));
        // A window that is gone is a change too.
        assert!(!same_places(&before, &after[1..], &[1]));
    }
}
