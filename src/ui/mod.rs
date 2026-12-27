//! Finding widgets on a desktop through the accessibility tree of its private bus.
//!
//! [`Ui::search`] lists elements that match a [`Query`]; [`Ui::locate`] finds the one
//! element a [`Target`] names. Both give [`Element`]s with a rectangle in logical desktop
//! pixels, which needs the window frame from the helper extension: see [`geometry`] for how
//! the two are put together and what was measured.
//!
//! Every call is bounded: see [`Limits`]. An application that does not answer costs at
//! most its own timeout, is reported in [`Found::timed_out`], and does not stop the search
//! of the other applications. All futures here do their work in the caller's task, so
//! dropping one stops it.

pub mod atspi;
pub mod geometry;
pub mod query;
pub mod roles;
pub mod tree;

use std::collections::HashSet;
use std::time::Duration;

use futures_util::future::join_all;
use tokio::sync::OnceCell;
use tokio::time::{Instant, timeout_at};
use zbus::Connection;

use atspi::{Bus, ObjRef, is_app_root};
use geometry::{
    AccWindow, Frame, Unknown, WindowMatch, centre, is_popup, match_window, offset, place,
    popup_rects,
};
pub use query::{FindOptions, Query, Target};
use roles::{Role, State, States};
use tree::{Accessibles, Fail, Filter, Hit, Root, Text, details, walk};
pub use tree::{Limits, TEXT_LIMIT};

use crate::capture::Rect;
use crate::error::{Error, Result};
use crate::shell::{ShellClient, Window};

/// How many matches a query for a single element looks at. More than one is an error, and
/// this many are listed in it.
const CANDIDATES: usize = 6;
/// Candidates named in an error message.
const CANDIDATES_SHOWN: usize = 5;
/// Characters of a name in an error message.
const NAME_SHOWN: usize = 40;

/// An element on the desktop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Element {
    /// Opaque. Valid while the element exists.
    pub id: String,
    pub role: Role,
    pub name: String,
    /// Cut to [`TEXT_LIMIT`] characters.
    pub text: Option<Text>,
    /// A password field: its text is never read.
    pub text_hidden: bool,
    pub states: States,
    /// The Shell window it is in, if known.
    pub window_id: Option<u64>,
    /// The Shell window that shows it: its window, or the popup of a menu or popover.
    pub surface: Option<u64>,
    /// The visible part in logical desktop pixels, or why it is not known.
    pub rect: std::result::Result<Rect, Unknown>,
}

impl Element {
    pub fn centre(&self) -> Option<(i32, i32)> {
        self.rect.ok().map(centre)
    }

    pub fn showing(&self) -> bool {
        self.states.showing()
    }
}

/// An application that did not answer in time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TimedOut {
    pub pid: u32,
    /// Its windows on the desktop.
    pub window_ids: Vec<u64>,
}

/// The result of a search.
#[derive(Debug, Clone)]
pub struct Found {
    /// In the order of the windows (bottom to top), and the tree inside a window.
    pub elements: Vec<Element>,
    /// More elements match than `elements` has.
    pub truncated: bool,
    pub timed_out: Vec<TimedOut>,
    /// `"depth"` or `"nodes"`: a limit stopped the search of some part of a tree.
    pub limits_hit: Vec<&'static str>,
    pub nodes_visited: usize,
    pub elapsed: Duration,
    /// The windows of the desktop as they were during the search.
    pub windows: Vec<Window>,
}

/// The result of [`Ui::round_trips`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RoundTrips {
    /// Every application that could be asked answered. The times are of those that gave a
    /// normal reply; there are none if no application could be asked.
    Answered(Vec<Duration>),
    /// An application did not answer in time.
    Silent,
}

/// One element, with the windows it was placed with.
#[derive(Debug, Clone)]
pub struct Located {
    pub element: Element,
    pub windows: Vec<Window>,
}

/// The accessibility side of one desktop.
pub struct Ui {
    session: Connection,
    shell: ShellClient,
    /// Part of every element id, see [`query::format_id`].
    token: String,
    bus: OnceCell<Bus>,
}

/// What a search of one application brings back.
#[derive(Default)]
struct AppFound {
    elements: Vec<Element>,
    truncated: bool,
    timed_out: bool,
    depth_limited: bool,
    node_limited: bool,
    nodes: usize,
}

/// A top-level window of an application, in the accessibility tree.
struct Top {
    node: ObjRef,
    showing: bool,
    matched: WindowMatch,
}

/// What is known about the Shell side of one top-level window.
struct Surface<'a> {
    matched: &'a WindowMatch,
    window: Option<&'a Window>,
    /// Popup surfaces of the app, in the order of the popup rectangles of the root.
    popups: Vec<&'a Window>,
}

impl Surface<'_> {
    fn rects(&self) -> Vec<Rect> {
        self.window
            .map(|top| popup_rects(top, &self.popups))
            .unwrap_or_default()
    }
}

fn gone_or(what: &str, fail: Fail) -> Error {
    match fail {
        Fail::Gone => Error::ElementGone(what.to_owned()),
        Fail::Failed(message) => Error::Accessibility(message),
    }
}

fn app_error(fail: Fail) -> Error {
    match fail {
        Fail::Gone => Error::Accessibility("the accessibility registry is gone".into()),
        Fail::Failed(message) => Error::Accessibility(message),
    }
}

/// The time one call may take.
#[derive(Clone, Copy)]
struct Budget {
    deadline: Instant,
    seconds: f64,
}

impl Budget {
    fn new(total: Duration) -> Self {
        Self {
            deadline: Instant::now() + total,
            seconds: total.as_secs_f64(),
        }
    }

    /// Runs a call that must end in time. `what` names it in the timeout error.
    async fn run<T>(&self, what: &str, call: impl Future<Output = T>) -> Result<T> {
        timeout_at(self.deadline, call)
            .await
            .map_err(|_| Error::Timeout {
                what: what.to_owned(),
                seconds: self.seconds,
            })
    }
}

impl Ui {
    pub fn new(session: Connection, shell: ShellClient, token: String) -> Self {
        Self {
            session,
            shell,
            token,
            bus: OnceCell::new(),
        }
    }

    async fn bus(&self) -> Result<&Bus> {
        self.bus
            .get_or_try_init(|| Bus::connect(&self.session))
            .await
    }

    /// Asks the main loop of each application with one of these processes a cheap question
    /// (the role of its accessibility root), all at once, and says how long each took. An
    /// application that does not answer within `budget` makes the result [`RoundTrips::Silent`].
    ///
    /// This is for a caller that needs to know that the applications have worked through
    /// what was sent to them before. It never fails: an application with no accessibility
    /// entry, an error reply or an accessibility bus that does not answer only means that
    /// there is nothing to wait for. A reply proves that the main loop ran, not that the
    /// application painted: GTK paints at a lower priority than it answers on D-Bus.
    pub async fn round_trips(&self, pids: &[i32], budget: Duration) -> RoundTrips {
        let deadline = Instant::now() + budget;
        let nothing = RoundTrips::Answered(Vec::new());
        if pids.is_empty() {
            return nothing;
        }
        let Ok(Ok(bus)) = timeout_at(deadline, self.bus()).await else {
            return nothing;
        };
        let Ok(Ok(apps)) = timeout_at(deadline, bus.apps()).await else {
            return nothing;
        };
        let Ok(owners) =
            timeout_at(deadline, join_all(apps.iter().map(|app| bus.pid(&app.bus)))).await
        else {
            return nothing;
        };
        let wanted: Vec<&ObjRef> = apps
            .iter()
            .zip(owners)
            .filter(|(_, pid)| {
                pid.as_ref()
                    .is_ok_and(|pid| i32::try_from(*pid).is_ok_and(|pid| pids.contains(&pid)))
            })
            .map(|(app, _)| app)
            .collect();
        let answers = join_all(wanted.iter().map(|app| async move {
            let started = Instant::now();
            match timeout_at(deadline, bus.role(app)).await {
                Ok(Ok(_)) => Some(Some(started.elapsed())),
                Ok(Err(_)) => Some(None),
                Err(_) => None,
            }
        }))
        .await;
        if answers.contains(&None) {
            return RoundTrips::Silent;
        }
        RoundTrips::Answered(answers.into_iter().flatten().flatten().collect())
    }

    /// Looks for elements. `query` needs a filter; see [`Query::validate_for_search`].
    pub async fn search(
        &self,
        query: &Query,
        options: &FindOptions,
        limits: &Limits,
    ) -> Result<Found> {
        query.validate_for_search()?;
        options.validate()?;
        let filter = query.compile(options.include_hidden)?;
        let started = Instant::now();
        let budget = Budget::new(limits.total_timeout);
        let deadline = budget.deadline;
        let bus = self.bus().await?;
        let windows = budget
            .run("the window list", self.shell.windows())
            .await??;
        let only_pid = match query.window_id {
            Some(id) => Some(
                windows
                    .iter()
                    .find(|w| w.id == id)
                    .ok_or(Error::WindowNotFound(id))?
                    .pid,
            ),
            None => None,
        };
        let apps = budget
            .run("the list of applications", bus.apps())
            .await?
            .map_err(app_error)?;
        let pids = budget
            .run(
                "the applications' processes",
                join_all(apps.iter().map(|app| bus.pid(&app.bus))),
            )
            .await?;

        // Only applications that have a window on this desktop: they are the ones whose
        // positions can be worked out, and it leaves out the Shell's own interface.
        let wanted = |pid: i32| only_pid.is_none_or(|only| only == pid);
        let app_deadline = deadline.min(started + limits.app_timeout);
        let search = Search {
            filter: &filter,
            window: query.window_id,
            limits,
            limit: options.limit,
            windows: &windows,
        };
        let mut jobs = Vec::new();
        for (app, pid) in apps.iter().zip(pids) {
            let Ok(pid) = pid else { continue };
            if i32::try_from(pid).is_ok_and(wanted) && windows.iter().any(|w| w.pid as u32 == pid) {
                jobs.push((app, pid));
            }
        }
        let results = join_all(
            jobs.iter()
                .map(|(app, pid)| self.search_app(bus, app, *pid, &search, app_deadline)),
        )
        .await;

        let mut ordered: Vec<(usize, AppFound)> = Vec::new();
        let mut timed_out = Vec::new();
        let mut limits_hit = Vec::new();
        let (mut truncated, mut nodes_visited) = (false, 0);
        for ((_, pid), found) in jobs.iter().zip(results) {
            let first = windows
                .iter()
                .position(|w| w.pid as u32 == *pid)
                .unwrap_or(0);
            if found.timed_out && !timed_out.iter().any(|t: &TimedOut| t.pid == *pid) {
                timed_out.push(TimedOut {
                    pid: *pid,
                    window_ids: windows
                        .iter()
                        .filter(|w| w.pid as u32 == *pid)
                        .map(|w| w.id)
                        .collect(),
                });
            }
            truncated |= found.truncated;
            nodes_visited += found.nodes;
            for (hit, name) in [
                (found.depth_limited, "depth"),
                (found.node_limited, "nodes"),
            ] {
                if hit && !limits_hit.contains(&name) {
                    limits_hit.push(name);
                }
            }
            ordered.push((first, found));
        }
        let mut elements: Vec<Element> = in_window_order(ordered)
            .into_iter()
            .flat_map(|found| found.elements)
            .collect();
        if elements.len() > options.limit {
            elements.truncate(options.limit);
            truncated = true;
        }
        Ok(Found {
            elements,
            truncated,
            timed_out,
            limits_hit,
            nodes_visited,
            elapsed: started.elapsed(),
            windows,
        })
    }

    /// Searches one application, or gives up at `deadline` with what it has.
    async fn search_app(
        &self,
        bus: &Bus,
        app: &ObjRef,
        pid: u32,
        search: &Search<'_>,
        deadline: Instant,
    ) -> AppFound {
        let mine: Vec<&Window> = search
            .windows
            .iter()
            .filter(|w| w.pid as u32 == pid)
            .collect();
        let Ok(tops) = timeout_at(deadline, self.tops(bus, app, &mine)).await else {
            return AppFound {
                timed_out: true,
                ..Default::default()
            };
        };
        // The popups of an app are its windows without title that no top-level is.
        let taken: HashSet<u64> = tops
            .iter()
            .filter_map(|t| match &t.matched {
                WindowMatch::One(id) => Some(*id),
                _ => None,
            })
            .collect();
        let popups: Vec<&Window> = mine
            .iter()
            .copied()
            .filter(|w| is_popup(w) && !taken.contains(&w.id))
            .collect();
        let wanted = |t: &Top| {
            (t.showing || search.filter.include_hidden)
                && search.window.is_none_or(|id| match &t.matched {
                    WindowMatch::One(one) => *one == id,
                    WindowMatch::Ambiguous(ids) => ids.contains(&id),
                    WindowMatch::None => false,
                })
        };
        let tops: Vec<&Top> = tops.iter().filter(|t| wanted(t)).collect();
        let surfaces: Vec<Surface> = tops
            .iter()
            .map(|t| {
                let window = match &t.matched {
                    WindowMatch::One(id) => mine.iter().copied().find(|w| w.id == *id),
                    _ => None,
                };
                Surface {
                    matched: &t.matched,
                    window,
                    popups: if window.is_some() {
                        popups.clone()
                    } else {
                        Vec::new()
                    },
                }
            })
            .collect();
        let roots: Vec<Root<ObjRef>> = tops
            .iter()
            .zip(&surfaces)
            .map(|(t, s)| Root {
                node: t.node.clone(),
                popups: s.rects(),
            })
            .collect();
        let walked = walk(
            bus,
            &roots,
            search.filter,
            search.limits,
            search.limit,
            deadline,
        )
        .await;

        let claimed: HashSet<(usize, usize)> = walked.claimed.iter().copied().collect();
        let elements = walked
            .hits
            .iter()
            .map(|hit| {
                let claimed_here: HashSet<usize> = claimed
                    .iter()
                    .filter(|(root, _)| *root == hit.root)
                    .map(|(_, popup)| *popup)
                    .collect();
                element(&self.token, hit, &surfaces[hit.root], &claimed_here)
            })
            .collect();
        AppFound {
            elements,
            truncated: walked.truncated,
            timed_out: walked.timed_out,
            depth_limited: walked.depth_limited,
            node_limited: walked.node_limited,
            nodes: walked.nodes_visited,
        }
    }

    /// The top-level windows of an application, and which Shell window each is.
    async fn tops(&self, bus: &Bus, app: &ObjRef, mine: &[&Window]) -> Vec<Top> {
        let children = bus.children(app).await.unwrap_or_default();
        join_all(children.into_iter().map(|node| async {
            let (name, states, rect) =
                tokio::join!(bus.name(&node), bus.states(&node), bus.extents(&node));
            let acc = AccWindow {
                title: name.unwrap_or_default(),
                size: rect.ok().map(|r| (r.width, r.height)),
            };
            Top {
                showing: states.is_ok_and(|s| s.showing()),
                matched: match_window(&acc, mine),
                node,
            }
        }))
        .await
    }

    /// The one element a target names, as it is now.
    ///
    /// A query that matches nothing is `element_not_found`, one that matches several is
    /// `element_ambiguous` (the candidates are in the message), and an id of an element that
    /// no longer exists is `element_gone`. Only showing elements are looked at.
    pub async fn locate(&self, target: &Target, limits: &Limits) -> Result<Located> {
        target.validate()?;
        match target {
            Target::Id(id) => self
                .locate_id(id, &Filter::default(), limits)
                .await?
                .ok_or_else(|| Error::ElementGone(id.clone())),
            Target::Query(query) => {
                let options = FindOptions {
                    include_hidden: false,
                    limit: CANDIDATES,
                };
                let mut found = self.search(query, &options, limits).await?;
                match found.elements.len() {
                    0 => Err(Error::ElementNotFound(not_found(query, &found))),
                    1 => Ok(Located {
                        element: found.elements.remove(0),
                        windows: found.windows,
                    }),
                    _ => Err(Error::ElementAmbiguous(ambiguous(query, &found))),
                }
            }
        }
    }

    /// The element with this id, or `None` if it exists but fails `filter`.
    pub async fn locate_id(
        &self,
        id: &str,
        filter: &Filter,
        limits: &Limits,
    ) -> Result<Option<Located>> {
        let budget = Budget::new(limits.total_timeout);
        let (bus_name, path) =
            query::parse_id(&self.token, id).ok_or_else(|| Error::ElementGone(id.to_owned()))?;
        let node = ObjRef {
            bus: bus_name.to_owned(),
            path: path.to_owned(),
        };
        let bus = self.bus().await?;
        let gone = |fail| gone_or(id, fail);

        // The way up to the top-level window, then the way back down with the rectangles.
        let mut chain = vec![node.clone()];
        while chain.len() < 128 {
            let parent = budget
                .run(
                    "the parent of an element",
                    bus.parent(chain.last().expect("not empty")),
                )
                .await?
                .map_err(gone)?;
            match parent {
                Some(parent) if !is_app_root(&parent) => chain.push(parent),
                _ => break,
            }
        }
        chain.reverse();
        let top = chain[0].clone();
        let steps =
            budget
                .run(
                    "the elements above an element",
                    join_all(chain.iter().map(|n| async {
                        tokio::join!(bus.role(n), bus.states(n), bus.extents(n))
                    })),
                )
                .await?;
        let (windows, pid) = budget
            .run("the window list", async {
                tokio::join!(self.shell.windows(), bus.pid(&node.bus))
            })
            .await?;
        let windows = windows?;
        let pid = pid.map_err(gone)? as i32;
        let mine: Vec<&Window> = windows.iter().filter(|w| w.pid == pid).collect();
        let (name, rect) = budget
            .run("the window of an element", async {
                tokio::join!(bus.name(&top), bus.extents(&top))
            })
            .await?;
        let acc = AccWindow {
            title: name.map_err(gone)?,
            size: rect.ok().map(|r| (r.width, r.height)),
        };
        let matched = match_window(&acc, &mine);
        let window = match &matched {
            WindowMatch::One(id) => mine.iter().copied().find(|w| w.id == *id),
            _ => None,
        };
        let popups: Vec<&Window> = mine
            .iter()
            .copied()
            .filter(|w| is_popup(w) && Some(w.id) != window.map(|t| t.id))
            .collect();
        let surface = Surface {
            matched: &matched,
            window,
            popups: if window.is_some() { popups } else { Vec::new() },
        };
        let popup_rects = surface.rects();

        let mut frame = Frame::default();
        let mut last = None;
        let mut claimed = HashSet::new();
        for (role, states, rect) in steps {
            let (role, states) = (role.map_err(gone)?, states.map_err(gone)?);
            let rect = rect.ok();
            let placed = place(frame, role, rect, &popup_rects);
            if frame.popup.is_none()
                && let Some(popup) = placed.popup
            {
                claimed.insert(popup);
            }
            frame = placed.frame;
            last = Some((role, states, rect, placed));
        }
        let (role, states, rect, placed) = last.expect("the chain has the element");
        if states.has(State::Defunct) {
            return Err(Error::ElementGone(id.to_owned()));
        }
        let showing = states.showing() && !placed.hidden;
        let states = if showing {
            states
        } else {
            states.without(State::Showing)
        };
        let Some(d) = budget
            .run("the element", details(bus, &node, role, filter))
            .await?
        else {
            return Ok(None);
        };
        let hit = Hit {
            node,
            root: 0,
            path: Vec::new(),
            role,
            states,
            name: d.name,
            text: d.text,
            text_hidden: d.text_hidden,
            rect: placed.visible.or(rect),
            popup: placed.popup,
        };
        let element = element(&self.token, &hit, &surface, &claimed);
        Ok(Some(Located { element, windows }))
    }
}

/// The results of the entries in the order of the windows (bottom to top), given the index
/// of the first window of each. One process can have several accessibility entries, so
/// the index is not a key: the order of equal indexes is kept, and no entry is lost.
fn in_window_order(mut found: Vec<(usize, AppFound)>) -> Vec<AppFound> {
    found.sort_by_key(|(first, _)| *first);
    found.into_iter().map(|(_, found)| found).collect()
}

/// An [`Element`] from a hit: puts it on the desktop, or says why that is not possible.
fn element(token: &str, hit: &Hit<ObjRef>, surface: &Surface, claimed: &HashSet<usize>) -> Element {
    let (window_id, rect, shown_by) = match (surface.matched, surface.window) {
        (WindowMatch::One(id), Some(top)) => {
            let (origin, shown_by) = match hit.popup {
                // Inside a popover, positions are relative to the buffer of the window.
                Some(popup) => (
                    (top.buffer[0], top.buffer[1]),
                    surface.popups.get(popup).map(|p| p.id),
                ),
                None => ((top.frame[0], top.frame[1]), Some(*id)),
            };
            let placed = hit.rect.map(|r| offset(r, origin));
            let rect = match placed {
                None => Err(Unknown::NoGeometry),
                Some(r) if hit.popup.is_none() && covered_by_unknown_popup(r, surface, claimed) => {
                    Err(Unknown::Popup)
                }
                Some(r) => Ok(r),
            };
            (Some(*id), rect, shown_by)
        }
        (WindowMatch::Ambiguous(_), _) => (None, Err(Unknown::AmbiguousWindow), None),
        _ => (None, Err(Unknown::NoWindow), None),
    };
    Element {
        id: query::format_id(token, &hit.node.bus, &hit.node.path),
        role: hit.role,
        name: hit.name.clone(),
        text: hit.text.clone(),
        text_hidden: hit.text_hidden,
        states: hit.states,
        window_id,
        surface: shown_by,
        rect,
    }
}

/// What one search of an application is told.
struct Search<'a> {
    filter: &'a Filter,
    window: Option<u64>,
    limits: &'a Limits,
    limit: usize,
    windows: &'a [Window],
}

/// Whether a popup that no part of the tree was matched to lies over `rect`. Its elements
/// would then be placed wrongly.
fn covered_by_unknown_popup(rect: Rect, surface: &Surface, claimed: &HashSet<usize>) -> bool {
    surface.popups.iter().enumerate().any(|(i, popup)| {
        !claimed.contains(&i) && rect.intersect(&Rect::from(popup.buffer)).is_some()
    })
}

fn short(name: &str) -> String {
    let cut: String = name.chars().take(NAME_SHOWN).collect();
    if name.chars().count() > NAME_SHOWN {
        format!("{cut}...")
    } else {
        cut
    }
}

fn not_found(query: &Query, found: &Found) -> String {
    let mut message = query.describe();
    if !found.timed_out.is_empty() {
        let pids: Vec<String> = found.timed_out.iter().map(|t| t.pid.to_string()).collect();
        message.push_str(&format!(
            " (the app with pid {} did not answer)",
            pids.join(", ")
        ));
    }
    message
}

/// The message for a query that matches more than one element: short, with the first few.
fn ambiguous(query: &Query, found: &Found) -> String {
    let count = found.elements.len();
    let list: Vec<String> = found
        .elements
        .iter()
        .take(CANDIDATES_SHOWN)
        .map(|e| {
            let window = e
                .window_id
                .map_or(String::new(), |w| format!(" in window {w}"));
            let at = e
                .centre()
                .map_or(String::new(), |(x, y)| format!(" at ({x}, {y})"));
            format!("{} {:?}{window}{at}", e.role, short(&e.name))
        })
        .collect();
    let more = if found.truncated || count > CANDIDATES_SHOWN {
        ", and more"
    } else {
        ""
    };
    format!(
        "{} elements match {}: {}{more}",
        if found.truncated {
            format!("{count}+")
        } else {
            count.to_string()
        },
        query.describe(),
        list.join("; ")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn window(id: u64, frame: [i32; 4], buffer: [i32; 4]) -> Window {
        Window {
            id,
            title: format!("window {id}"),
            app_id: String::new(),
            pid: 7,
            focused: false,
            monitor: 0,
            frame,
            buffer,
        }
    }

    fn hit(rect: Option<Rect>, popup: Option<usize>) -> Hit<ObjRef> {
        Hit {
            node: ObjRef {
                bus: ":1.4".into(),
                path: "/org/a11y/atspi/accessible/abc".into(),
            },
            root: 0,
            path: vec![0, 1],
            role: Role::parse("button").unwrap(),
            states: States::from_words(&[1 << State::Showing as u32]),
            name: "Press me".into(),
            text: None,
            text_hidden: false,
            rect,
            popup,
        }
    }

    fn rect(x: i32, y: i32, w: i32, h: i32) -> Option<Rect> {
        Some(Rect::new(x, y, w, h))
    }

    #[test]
    fn an_element_is_placed_from_the_frame_of_its_window() {
        let top = window(10, [100, 50, 640, 480], [86, 38, 668, 508]);
        let surface = Surface {
            matched: &WindowMatch::One(10),
            window: Some(&top),
            popups: vec![],
        };
        let e = element(
            "tok",
            &hit(rect(20, 30, 100, 24), None),
            &surface,
            &HashSet::new(),
        );
        assert_eq!(e.rect, Ok(Rect::new(120, 80, 100, 24)));
        assert_eq!(e.centre(), Some((170, 92)));
        assert_eq!((e.window_id, e.surface), (Some(10), Some(10)));
        assert!(e.id.starts_with("tok@"), "{}", e.id);
        assert!(e.showing());
    }

    #[test]
    fn an_element_in_a_popup_is_placed_from_the_buffer_and_shown_by_the_popup() {
        let top = window(10, [100, 50, 640, 480], [86, 38, 668, 508]);
        let popup = window(11, [190, 200, 120, 80], [187, 198, 126, 86]);
        let surface = Surface {
            matched: &WindowMatch::One(10),
            window: Some(&top),
            popups: vec![&popup],
        };
        let e = element(
            "tok",
            &hit(rect(104, 160, 100, 30), Some(0)),
            &surface,
            &HashSet::from([0]),
        );
        assert_eq!(e.rect, Ok(Rect::new(190, 198, 100, 30)));
        // It belongs to the window, and the popup shows it.
        assert_eq!((e.window_id, e.surface), (Some(10), Some(11)));
    }

    #[test]
    fn an_element_without_a_known_window_has_no_position() {
        let top = window(10, [0, 0, 100, 100], [0, 0, 100, 100]);
        let twins = WindowMatch::Ambiguous(vec![10, 11]);
        let surface = Surface {
            matched: &twins,
            window: Some(&top),
            popups: vec![],
        };
        let e = element(
            "tok",
            &hit(rect(1, 1, 5, 5), None),
            &surface,
            &HashSet::new(),
        );
        assert_eq!(e.rect, Err(Unknown::AmbiguousWindow));
        assert_eq!((e.window_id, e.surface), (None, None));
        assert_eq!(e.centre(), None);

        let none = WindowMatch::None;
        let surface = Surface {
            matched: &none,
            window: None,
            popups: vec![],
        };
        let e = element(
            "tok",
            &hit(rect(1, 1, 5, 5), None),
            &surface,
            &HashSet::new(),
        );
        assert_eq!(e.rect, Err(Unknown::NoWindow));
    }

    #[test]
    fn an_element_without_a_rectangle_says_so() {
        let top = window(10, [0, 0, 100, 100], [0, 0, 100, 100]);
        let surface = Surface {
            matched: &WindowMatch::One(10),
            window: Some(&top),
            popups: vec![],
        };
        let e = element("tok", &hit(None, None), &surface, &HashSet::new());
        assert_eq!(e.rect, Err(Unknown::NoGeometry));
        assert_eq!(e.window_id, Some(10));
    }

    #[test]
    fn a_popup_that_nothing_was_matched_to_makes_the_places_under_it_unknown() {
        let top = window(10, [100, 50, 640, 480], [86, 38, 668, 508]);
        let popup = window(11, [190, 200, 120, 80], [187, 198, 126, 86]);
        let surface = Surface {
            matched: &WindowMatch::One(10),
            window: Some(&top),
            popups: vec![&popup],
        };
        // Under the popup, and unclaimed: not known. Away from it: known. Claimed: known.
        let under = hit(rect(90, 150, 40, 20), None);
        let e = element("tok", &under, &surface, &HashSet::new());
        assert_eq!(e.rect, Err(Unknown::Popup));
        let e = element("tok", &under, &surface, &HashSet::from([0]));
        assert!(e.rect.is_ok());
        let away = hit(rect(5, 5, 40, 20), None);
        assert!(
            element("tok", &away, &surface, &HashSet::new())
                .rect
                .is_ok()
        );
    }

    fn found(elements: Vec<Element>, truncated: bool) -> Found {
        Found {
            elements,
            truncated,
            timed_out: vec![],
            limits_hit: vec![],
            nodes_visited: 0,
            elapsed: Duration::ZERO,
            windows: vec![],
        }
    }

    fn sample(name: &str, at: Option<Rect>) -> Element {
        Element {
            id: "tok@:1.4~secret-id".into(),
            role: Role::parse("button").unwrap(),
            name: name.into(),
            text: None,
            text_hidden: false,
            states: States::default(),
            window_id: Some(3),
            surface: Some(3),
            rect: at.ok_or(Unknown::NoGeometry),
        }
    }

    #[test]
    fn the_message_for_an_ambiguous_query_is_short_and_has_no_ids() {
        let query = Query {
            role: Some("button".into()),
            ..Default::default()
        };
        let long = "x".repeat(100);
        let all: Vec<Element> = (0..6)
            .map(|i| sample(&format!("b{i}{long}"), Some(Rect::new(10 * i, 0, 20, 10))))
            .collect();
        let message = ambiguous(&query, &found(all, false));
        assert!(
            message.starts_with("6 elements match role \"button\": "),
            "{message}"
        );
        assert!(message.contains("button \"b0xxx"), "{message}");
        assert!(message.contains("in window 3 at (10, 5)"), "{message}");
        assert!(message.contains("..."), "the long name is cut: {message}");
        assert!(message.ends_with(", and more"), "{message}");
        assert!(!message.contains("b5"), "only five are listed: {message}");
        assert!(!message.contains("secret-id"), "{message}");
        assert!(message.len() < 800, "{} bytes", message.len());

        let two = vec![sample("a", None), sample("b", None)];
        let message = ambiguous(&query, &found(two, true));
        assert!(message.starts_with("2+ elements match"), "{message}");
        assert!(
            !message.contains(" at ("),
            "no position, none shown: {message}"
        );
    }

    #[test]
    fn the_message_for_a_missing_element_names_an_app_that_did_not_answer() {
        let query = Query {
            name: Some("Save".into()),
            window_id: Some(4),
            ..Default::default()
        };
        let mut result = found(vec![], false);
        assert_eq!(not_found(&query, &result), "name \"Save\", in window 4");
        result.timed_out.push(TimedOut {
            pid: 321,
            window_ids: vec![4],
        });
        let message = not_found(&query, &result);
        assert!(message.contains("pid 321 did not answer"), "{message}");
    }

    #[test]
    fn two_entries_of_one_process_both_keep_their_elements_in_order() {
        let entry = |name: &str| AppFound {
            elements: vec![sample(name, None)],
            ..Default::default()
        };
        // Entries 0 and 1 belong to the same process, so they have the same first window.
        let ordered = in_window_order(vec![
            (3, entry("later app")),
            (1, entry("same process, first entry")),
            (1, entry("same process, second entry")),
        ]);
        let names: Vec<_> = ordered
            .iter()
            .flat_map(|f| f.elements.iter().map(|e| e.name.as_str()))
            .collect();
        assert_eq!(
            names,
            [
                "same process, first entry",
                "same process, second entry",
                "later app"
            ]
        );
    }

    #[test]
    fn failures_map_to_the_error_codes_of_the_tools() {
        assert_eq!(gone_or("x", Fail::Gone).code(), "element_gone");
        assert_eq!(
            gone_or("x", Fail::Failed("boom".into())).code(),
            "accessibility_failed"
        );
        assert_eq!(app_error(Fail::Gone).code(), "accessibility_failed");
        assert_eq!(
            app_error(Fail::Failed("b".into())).code(),
            "accessibility_failed"
        );
    }
}
