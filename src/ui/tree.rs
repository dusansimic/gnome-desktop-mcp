//! A bounded search of an accessibility tree.
//!
//! The walk is generic over [`Accessibles`], so its limits and its handling of an app that
//! hangs are tested against an invented tree. It goes level by level, so that when a limit
//! cuts the search it is the deep part of the tree that is lost. Each level is fetched with
//! a bounded number of calls in flight.
//!
//! The limits are: depth, number of nodes visited, number of results, and a deadline. A
//! call that is still waiting at the deadline is dropped, and what was found so far is kept.

use std::fmt::Debug;
use std::future::Future;
use std::hash::Hash;
use std::time::Duration;

use futures_util::StreamExt;
use futures_util::stream;
use tokio::time::{Instant, timeout_at};

use super::geometry::{Frame, place};
use super::roles::{Role, State, States};
use crate::capture::Rect;

/// Calls in flight at once. More only queues them in the application, which answers one
/// call at a time.
pub const CONCURRENCY: usize = 24;
/// Characters of a text or name that tools return.
pub const TEXT_LIMIT: usize = 200;
/// Characters of a text that are read to match a `text` filter.
pub const MATCH_TEXT_LIMIT: usize = 4096;

/// Why a call on an element failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fail {
    /// The element, or its application, no longer exists.
    Gone,
    Failed(String),
}

/// The interfaces of an element that we use.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Caps {
    pub component: bool,
    pub text: bool,
}

/// The start of an element's text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Text {
    pub text: String,
    /// The element has more text than was read.
    pub truncated: bool,
}

type R<T> = std::result::Result<T, Fail>;

/// What the search needs from an accessibility tree.
pub trait Accessibles: Sync {
    type Ref: Clone + Send + Sync + Eq + Hash + Debug;

    fn role(&self, r: &Self::Ref) -> impl Future<Output = R<Role>> + Send;
    fn states(&self, r: &Self::Ref) -> impl Future<Output = R<States>> + Send;
    fn children(&self, r: &Self::Ref) -> impl Future<Output = R<Vec<Self::Ref>>> + Send;
    fn name(&self, r: &Self::Ref) -> impl Future<Output = R<String>> + Send;
    fn caps(&self, r: &Self::Ref) -> impl Future<Output = R<Caps>> + Send;
    /// At most `max_chars` characters from the start.
    fn text(&self, r: &Self::Ref, max_chars: usize) -> impl Future<Output = R<Text>> + Send;
    /// The rectangle relative to the top-level window.
    fn extents(&self, r: &Self::Ref) -> impl Future<Output = R<Rect>> + Send;
}

/// What an element must be like to be a result. `name` and `text` are lower case.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Filter {
    pub role: Option<Role>,
    pub name: Option<String>,
    pub text: Option<String>,
    /// Also elements that are not showing, and what is below them.
    pub include_hidden: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    pub max_depth: usize,
    pub max_nodes: usize,
    /// For one application.
    pub app_timeout: Duration,
    /// For a whole call, including the wait for the applications.
    pub total_timeout: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_depth: 32,
            max_nodes: 4000,
            app_timeout: Duration::from_secs(3),
            total_timeout: Duration::from_secs(5),
        }
    }
}

/// A top-level window to search, with the rectangles of the popup surfaces that belong to
/// it (see [`super::geometry::popup_rects`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Root<N> {
    pub node: N,
    pub popups: Vec<Rect>,
}

/// An element that passed the filter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hit<N> {
    pub node: N,
    /// Index of the root (the top-level window) it was found under.
    pub root: usize,
    /// Child indexes from the root; they put results in tree order.
    pub path: Vec<u32>,
    pub role: Role,
    /// Showing is cleared for an element that is cut away by a window or a scroll pane.
    pub states: States,
    pub name: String,
    pub text: Option<Text>,
    /// A password field: its text is never read.
    pub text_hidden: bool,
    /// The part that can be seen, relative to the window (to its buffer inside a popup).
    /// `None` if the element has no position.
    pub rect: Option<Rect>,
    /// The popup of the root that contains it.
    pub popup: Option<usize>,
}

/// What a search found and which limit stopped it, if any.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Walked<N> {
    /// In tree order, at most as many as were asked for.
    pub hits: Vec<Hit<N>>,
    /// More elements match than `hits` has.
    pub truncated: bool,
    /// The deadline passed before the search was done.
    pub timed_out: bool,
    pub nodes_visited: usize,
    pub depth_limited: bool,
    pub node_limited: bool,
    /// `(root, popup)` of every popup whose root was found in the tree.
    pub claimed: Vec<(usize, usize)>,
}

impl<N> Default for Walked<N> {
    fn default() -> Self {
        Self {
            hits: Vec::new(),
            truncated: false,
            timed_out: false,
            nodes_visited: 0,
            depth_limited: false,
            node_limited: false,
            claimed: Vec::new(),
        }
    }
}

struct Item<N> {
    node: N,
    root: usize,
    path: Vec<u32>,
    depth: usize,
    frame: Frame,
}

struct Inspected<N> {
    root: usize,
    path: Vec<u32>,
    depth: usize,
    frame: Frame,
    children: Vec<N>,
    hit: Option<Hit<N>>,
    /// The element is the root of this popup.
    claims: Option<usize>,
}

/// Cuts a string to `max` characters.
pub fn cut(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

fn matches(haystack: &str, needle_lower: &str) -> bool {
    haystack.to_lowercase().contains(needle_lower)
}

/// Reads one element: its role, states and rectangle, its children, and, when it passes the
/// filter, the rest. `None` for an element that is gone, not showing (unless hidden ones are
/// wanted), cut away, or unreadable.
async fn inspect<T: Accessibles>(
    tree: &T,
    item: Item<T::Ref>,
    popups: &[Rect],
    filter: &Filter,
) -> Option<Inspected<T::Ref>> {
    let Item {
        node,
        root,
        path,
        depth,
        frame,
    } = item;
    let (role, states, rect) =
        tokio::join!(tree.role(&node), tree.states(&node), tree.extents(&node));
    let (role, states) = (role.ok()?, states.ok()?);
    let rect = rect.ok();
    if states.has(State::Defunct) {
        return None;
    }
    let placed = place(frame, role, rect, popups);
    let showing = states.showing() && !placed.hidden;
    if !showing && !filter.include_hidden {
        return None;
    }
    let states = if showing {
        states
    } else {
        states.without(State::Showing)
    };
    let candidate = filter.role.is_none_or(|wanted| wanted == role);
    let (children, details) = tokio::join!(
        async { tree.children(&node).await.unwrap_or_default() },
        async {
            if candidate {
                details(tree, &node, role, filter).await
            } else {
                None
            }
        }
    );
    let hit = details.map(|d| Hit {
        node: node.clone(),
        root,
        path: path.clone(),
        role,
        states,
        name: d.name,
        text: d.text,
        text_hidden: d.text_hidden,
        // A hidden element keeps its whole rectangle, for the caller that asked for it.
        rect: placed.visible.or(rect),
        popup: placed.popup,
    });
    Some(Inspected {
        root,
        path,
        depth,
        frame: placed.frame,
        children,
        hit,
        claims: placed.popup.filter(|_| frame.popup.is_none()),
    })
}

pub struct Details {
    pub name: String,
    pub text: Option<Text>,
    pub text_hidden: bool,
}

/// Name and text of an element, or `None` if it fails the name or text filter.
pub async fn details<T: Accessibles>(
    tree: &T,
    node: &T::Ref,
    role: Role,
    filter: &Filter,
) -> Option<Details> {
    let (name, caps) = tokio::join!(tree.name(node), tree.caps(node));
    let name = name.ok()?;
    let caps = caps.unwrap_or_default();
    if filter.name.as_ref().is_some_and(|n| !matches(&name, n)) {
        return None;
    }
    // A password is never read, and never matches a text filter either.
    let text_hidden = role.is_password() && caps.text;
    let limit = if filter.text.is_some() {
        MATCH_TEXT_LIMIT
    } else {
        TEXT_LIMIT
    };
    let text = if caps.text && !text_hidden {
        tree.text(node, limit).await.ok()
    } else {
        None
    };
    if let Some(wanted) = &filter.text
        && !text.as_ref().is_some_and(|t| matches(&t.text, wanted))
    {
        return None;
    }
    let text = text.map(|t| Text {
        truncated: t.truncated || t.text.chars().count() > TEXT_LIMIT,
        text: cut(&t.text, TEXT_LIMIT),
    });
    Some(Details {
        name: cut(&name, TEXT_LIMIT),
        text,
        text_hidden,
    })
}

/// Searches below `roots` until `deadline`.
pub async fn walk<T: Accessibles>(
    tree: &T,
    roots: &[Root<T::Ref>],
    filter: &Filter,
    limits: &Limits,
    max_results: usize,
    deadline: Instant,
) -> Walked<T::Ref> {
    let mut out = Walked::default();
    let mut level: Vec<Item<T::Ref>> = roots
        .iter()
        .enumerate()
        .map(|(root, r)| Item {
            node: r.node.clone(),
            root,
            path: Vec::new(),
            depth: 0,
            frame: Frame::default(),
        })
        .collect();
    'levels: while !level.is_empty() {
        let room = limits.max_nodes.saturating_sub(out.nodes_visited);
        if level.len() > room {
            level.truncate(room);
            out.node_limited = true;
        }
        if level.is_empty() {
            break;
        }
        out.nodes_visited += level.len();
        let mut next = Vec::new();
        let mut inflight = stream::iter(level.into_iter().map(|item| {
            let popups = &roots[item.root].popups;
            inspect(tree, item, popups, filter)
        }))
        .buffer_unordered(CONCURRENCY);
        loop {
            match timeout_at(deadline, inflight.next()).await {
                Err(_) => {
                    out.timed_out = true;
                    break 'levels;
                }
                Ok(None) => break,
                Ok(Some(None)) => {}
                Ok(Some(Some(inspected))) => {
                    let Inspected {
                        root,
                        path,
                        depth,
                        frame,
                        children,
                        hit,
                        claims,
                    } = inspected;
                    if let Some(popup) = claims {
                        out.claimed.push((root, popup));
                    }
                    if depth >= limits.max_depth {
                        // Below the limit, nothing is searched; this only says so.
                        out.depth_limited |= !children.is_empty();
                    } else {
                        for (index, child) in children.into_iter().enumerate() {
                            let mut path = path.clone();
                            path.push(index as u32);
                            next.push(Item {
                                node: child,
                                root,
                                path,
                                depth: depth + 1,
                                frame,
                            });
                        }
                    }
                    if let Some(hit) = hit {
                        out.hits.push(hit);
                        if out.hits.len() > max_results {
                            out.truncated = true;
                            out.hits.truncate(max_results);
                            break 'levels;
                        }
                    }
                }
            }
        }
        level = next;
    }
    out.hits
        .sort_by(|a, b| (a.root, &a.path).cmp(&(b.root, &b.path)));
    out
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Mutex;

    use super::*;

    const SHOWING: [u32; 1] = [(1 << 25) | (1 << 8)];
    const HIDDEN: [u32; 1] = [1 << 8];

    struct Node {
        role: &'static str,
        name: String,
        text: Option<String>,
        rect: Option<Rect>,
        states: [u32; 1],
        children: Vec<u32>,
        /// Never answers.
        hangs: bool,
    }

    /// An invented tree. Node 0 is the window.
    #[derive(Default)]
    struct Fake {
        nodes: HashMap<u32, Node>,
        /// Text of which element ids was read.
        text_reads: Mutex<Vec<u32>>,
    }

    impl Fake {
        fn add(
            &mut self,
            parent: Option<u32>,
            id: u32,
            role: &'static str,
            name: &str,
        ) -> &mut Node {
            if let Some(parent) = parent {
                self.nodes.get_mut(&parent).unwrap().children.push(id);
            }
            self.nodes.insert(
                id,
                Node {
                    role,
                    name: name.to_owned(),
                    text: None,
                    rect: Some(Rect::new(0, 0, 100, 100)),
                    states: SHOWING,
                    children: Vec::new(),
                    hangs: false,
                },
            );
            self.nodes.get_mut(&id).unwrap()
        }

        /// A window and `count` buttons below it, named "button 1" and so on.
        fn with_buttons(count: u32) -> Self {
            let mut tree = Fake::default();
            tree.add(None, 0, "frame", "Window").rect = Some(Rect::new(0, 0, 640, 480));
            for i in 1..=count {
                tree.add(Some(0), i, "button", &format!("Button {i}"));
            }
            tree
        }

        fn node(&self, r: &u32) -> &Node {
            self.nodes.get(r).expect("a node of the tree")
        }
    }

    async fn maybe_hang(node: &Node) {
        if node.hangs {
            std::future::pending::<()>().await;
        }
    }

    impl Accessibles for Fake {
        type Ref = u32;

        async fn role(&self, r: &u32) -> R<Role> {
            let node = self.node(r);
            maybe_hang(node).await;
            Ok(Role::parse(node.role).expect("a known role"))
        }
        async fn states(&self, r: &u32) -> R<States> {
            Ok(States::from_words(&self.node(r).states))
        }
        async fn children(&self, r: &u32) -> R<Vec<u32>> {
            Ok(self.node(r).children.clone())
        }
        async fn name(&self, r: &u32) -> R<String> {
            Ok(self.node(r).name.clone())
        }
        async fn caps(&self, r: &u32) -> R<Caps> {
            let node = self.node(r);
            Ok(Caps {
                component: node.rect.is_some(),
                text: node.text.is_some(),
            })
        }
        async fn text(&self, r: &u32, max_chars: usize) -> R<Text> {
            self.text_reads.lock().unwrap().push(*r);
            let text = self.node(r).text.clone().ok_or(Fail::Gone)?;
            Ok(Text {
                truncated: text.chars().count() > max_chars,
                text: cut(&text, max_chars),
            })
        }
        async fn extents(&self, r: &u32) -> R<Rect> {
            self.node(r).rect.ok_or(Fail::Failed("no component".into()))
        }
    }

    fn roots() -> Vec<Root<u32>> {
        vec![Root {
            node: 0,
            popups: Vec::new(),
        }]
    }

    fn soon() -> Instant {
        Instant::now() + Duration::from_secs(5)
    }

    fn filter(role: Option<&str>, name: Option<&str>, text: Option<&str>) -> Filter {
        Filter {
            role: role.map(|r| Role::parse(r).unwrap()),
            name: name.map(str::to_lowercase),
            text: text.map(str::to_lowercase),
            include_hidden: false,
        }
    }

    async fn run(tree: &Fake, filter: &Filter, limits: Limits, max_results: usize) -> Walked<u32> {
        walk(tree, &roots(), filter, &limits, max_results, soon()).await
    }

    fn ids(walked: &Walked<u32>) -> Vec<u32> {
        walked.hits.iter().map(|h| h.node).collect()
    }

    #[tokio::test]
    async fn filters_combine_and_ignore_case() {
        let mut tree = Fake::with_buttons(3);
        tree.add(Some(0), 4, "label", "Button 4").text = Some("Hello World".into());
        tree.add(Some(0), 5, "text", "").text = Some("hello there".into());

        let limits = Limits::default();
        let all = run(&tree, &filter(Some("button"), None, None), limits, 20).await;
        assert_eq!(ids(&all), [1, 2, 3]);
        let by_name = run(&tree, &filter(None, Some("BUTTON"), None), limits, 20).await;
        assert_eq!(ids(&by_name), [1, 2, 3, 4], "any role with the name");
        let both = run(
            &tree,
            &filter(Some("label"), Some("button"), None),
            limits,
            20,
        )
        .await;
        assert_eq!(ids(&both), [4]);
        let by_text = run(&tree, &filter(None, None, Some("HELLO")), limits, 20).await;
        assert_eq!(ids(&by_text), [4, 5]);
        let none = run(
            &tree,
            &filter(Some("button"), Some("nothing"), None),
            limits,
            20,
        )
        .await;
        assert!(none.hits.is_empty() && !none.truncated);
    }

    #[tokio::test]
    async fn a_hit_carries_name_text_states_and_position() {
        let mut tree = Fake::with_buttons(1);
        tree.add(Some(0), 2, "text", "Search").text = Some("query".into());
        tree.nodes.get_mut(&2).unwrap().rect = Some(Rect::new(8, 163, 624, 34));
        let walked = run(
            &tree,
            &filter(Some("text"), None, None),
            Limits::default(),
            20,
        )
        .await;
        let hit = &walked.hits[0];
        assert_eq!(hit.name, "Search");
        assert_eq!(hit.text.as_ref().map(|t| t.text.as_str()), Some("query"));
        assert_eq!(hit.rect, Some(Rect::new(8, 163, 624, 34)));
        assert!(hit.states.showing() && !hit.text_hidden);
        assert_eq!((hit.root, hit.path.clone(), hit.popup), (0, vec![1], None));
    }

    #[tokio::test]
    async fn a_password_is_never_read_and_never_matches_a_text_filter() {
        let mut tree = Fake::with_buttons(0);
        tree.add(Some(0), 1, "password text", "Password").text = Some("hunter2".into());
        tree.add(Some(0), 2, "text", "Name").text = Some("hunter2 too".into());
        let limits = Limits::default();

        let walked = run(
            &tree,
            &filter(Some("password text"), None, None),
            limits,
            20,
        )
        .await;
        let hit = &walked.hits[0];
        assert!(hit.text.is_none() && hit.text_hidden);
        let by_text = run(&tree, &filter(None, None, Some("hunter2")), limits, 20).await;
        assert_eq!(ids(&by_text), [2]);
        assert!(
            !tree.text_reads.lock().unwrap().contains(&1),
            "its text was read"
        );
    }

    #[tokio::test]
    async fn only_showing_elements_unless_hidden_ones_are_wanted() {
        let mut tree = Fake::with_buttons(1);
        tree.add(Some(0), 2, "panel", "Closed").states = HIDDEN;
        tree.add(Some(2), 3, "button", "Inside closed");
        let limits = Limits::default();

        let shown = run(&tree, &filter(Some("button"), None, None), limits, 20).await;
        assert_eq!(ids(&shown), [1]);
        assert!(shown.nodes_visited <= 3, "the closed part is not searched");

        let mut all = filter(Some("button"), None, None);
        all.include_hidden = true;
        let walked = run(&tree, &all, limits, 20).await;
        assert_eq!(ids(&walked), [1, 3]);
    }

    #[tokio::test]
    async fn results_are_cut_at_the_limit_and_listed_in_tree_order() {
        let mut tree = Fake::with_buttons(0);
        // Two levels: the deep ones must not come before the shallow ones in the list.
        tree.add(Some(0), 1, "panel", "");
        tree.add(Some(1), 2, "button", "deep 1");
        tree.add(Some(1), 3, "button", "deep 2");
        tree.add(Some(0), 4, "button", "shallow");
        let f = filter(Some("button"), None, None);
        let limits = Limits::default();

        let all = run(&tree, &f, limits, 20).await;
        assert_eq!(ids(&all), [2, 3, 4], "tree order");
        assert!(!all.truncated);
        let exact = run(&tree, &f, limits, 3).await;
        assert_eq!(exact.hits.len(), 3);
        assert!(!exact.truncated, "exactly the limit is not truncated");
        let cut = run(&tree, &f, limits, 2).await;
        assert_eq!(cut.hits.len(), 2);
        assert!(cut.truncated);
        assert!(ids(&cut).contains(&4), "the shallow one comes first");
        let one = run(&tree, &f, limits, 1).await;
        assert!(one.truncated && one.hits.len() == 1);
    }

    #[tokio::test]
    async fn depth_and_node_limits_stop_the_search_and_say_so() {
        let mut tree = Fake::with_buttons(0);
        tree.add(Some(0), 1, "panel", "");
        tree.add(Some(1), 2, "panel", "");
        tree.add(Some(2), 3, "button", "deep");
        let f = filter(Some("button"), None, None);

        let shallow = Limits {
            max_depth: 2,
            ..Limits::default()
        };
        let walked = run(&tree, &f, shallow, 20).await;
        assert!(walked.hits.is_empty() && walked.depth_limited);
        let deep = Limits {
            max_depth: 3,
            ..Limits::default()
        };
        let walked = run(&tree, &f, deep, 20).await;
        assert_eq!(ids(&walked), [3]);
        assert!(!walked.depth_limited);

        let wide = Fake::with_buttons(50);
        let few = Limits {
            max_nodes: 10,
            ..Limits::default()
        };
        let walked = run(&wide, &f, few, 100).await;
        assert!(walked.node_limited);
        assert_eq!(walked.nodes_visited, 10);
        assert!(walked.hits.len() < 10, "the window is one of the ten");
    }

    #[tokio::test]
    async fn an_element_that_hangs_ends_the_search_at_the_deadline_with_what_was_found() {
        let mut tree = Fake::with_buttons(3);
        tree.add(Some(0), 4, "panel", "stuck").hangs = true;
        let started = std::time::Instant::now();
        let deadline = Instant::now() + Duration::from_millis(150);
        let f = filter(Some("button"), None, None);

        let walked = walk(&tree, &roots(), &f, &Limits::default(), 20, deadline).await;

        assert!(walked.timed_out);
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "the call ended at the deadline, not when the node answered: {:?}",
            started.elapsed()
        );
        // The buttons are in the same level as the stuck panel. The level was not finished,
        // so nothing under it was read.
        assert!(walked.nodes_visited <= 5, "{}", walked.nodes_visited);
        assert!(walked.hits.len() <= 3);
    }

    #[tokio::test]
    async fn what_was_found_before_a_hang_is_kept() {
        let mut tree = Fake::with_buttons(2);
        tree.add(Some(0), 3, "panel", "container");
        tree.add(Some(3), 4, "button", "never reached").hangs = true;
        let deadline = Instant::now() + Duration::from_millis(150);
        let f = filter(Some("button"), None, None);

        let walked = walk(&tree, &roots(), &f, &Limits::default(), 20, deadline).await;

        assert!(walked.timed_out);
        assert_eq!(
            ids(&walked),
            [1, 2],
            "the buttons of the earlier level are kept"
        );
    }

    #[tokio::test]
    async fn long_texts_are_cut_but_the_filter_sees_further() {
        let mut tree = Fake::with_buttons(0);
        let long = format!("{}needle", "x".repeat(300));
        tree.add(Some(0), 1, "text", "Doc").text = Some(long);
        let limits = Limits::default();

        let plain = run(&tree, &filter(Some("text"), None, None), limits, 20).await;
        let text = plain.hits[0].text.as_ref().unwrap();
        assert_eq!(text.text.chars().count(), TEXT_LIMIT);
        assert!(text.truncated);
        let found = run(&tree, &filter(None, None, Some("NEEDLE")), limits, 20).await;
        assert_eq!(
            ids(&found),
            [1],
            "the text filter reads more than is returned"
        );
        assert_eq!(
            found.hits[0].text.as_ref().unwrap().text.chars().count(),
            TEXT_LIMIT
        );
    }

    #[tokio::test]
    async fn rows_scrolled_out_of_a_scroll_pane_are_not_results() {
        let mut tree = Fake::with_buttons(0);
        tree.add(Some(0), 1, "scroll pane", "").rect = Some(Rect::new(8, 372, 624, 100));
        for (n, y) in [(2, 380), (3, 460), (4, 600)] {
            tree.add(Some(1), n, "list item", &format!("row {n}")).rect =
                Some(Rect::new(8, y, 624, 22));
        }
        let f = filter(Some("list item"), None, None);

        let walked = run(&tree, &f, Limits::default(), 20).await;
        assert_eq!(ids(&walked), [2, 3]);
        assert_eq!(
            walked.hits[1].rect,
            Some(Rect::new(8, 460, 624, 12)),
            "cut by the pane"
        );
        let mut all = f.clone();
        all.include_hidden = true;
        let walked = run(&tree, &all, Limits::default(), 20).await;
        assert_eq!(ids(&walked), [2, 3, 4]);
        assert!(!walked.hits[2].states.showing(), "cut away: not showing");
    }

    #[tokio::test]
    async fn the_root_of_a_popover_is_found_by_its_rectangle() {
        let mut tree = Fake::with_buttons(0);
        tree.add(Some(0), 1, "button", "Menu");
        tree.add(Some(1), 2, "menu", "popup").rect = Some(Rect::new(-1, 565, 129, 90));
        tree.add(Some(2), 3, "menu item", "First").rect = Some(Rect::new(2, 579, 111, 30));
        let roots = vec![Root {
            node: 0,
            popups: vec![Rect::new(-1, 565, 129, 90)],
        }];
        let f = filter(Some("menu item"), None, None);

        let walked = walk(&tree, &roots, &f, &Limits::default(), 20, soon()).await;

        assert_eq!(ids(&walked), [3]);
        assert_eq!(walked.hits[0].popup, Some(0));
        assert_eq!(walked.claimed, [(0, 0)]);
        // Without the popup rectangle the menu is below the window and not visible.
        let plain = walk(
            &tree,
            &super::tests::roots(),
            &f,
            &Limits::default(),
            20,
            soon(),
        )
        .await;
        assert!(plain.hits.is_empty() && plain.claimed.is_empty());
    }

    #[tokio::test]
    async fn several_windows_keep_their_order() {
        let mut tree = Fake::with_buttons(1);
        tree.add(None, 10, "frame", "Other").rect = Some(Rect::new(0, 0, 100, 100));
        tree.add(Some(10), 11, "button", "in other");
        let roots = vec![
            Root {
                node: 10,
                popups: Vec::new(),
            },
            Root {
                node: 0,
                popups: Vec::new(),
            },
        ];
        let f = filter(Some("button"), None, None);
        let walked = walk(&tree, &roots, &f, &Limits::default(), 20, soon()).await;
        let found: Vec<(usize, u32)> = walked.hits.iter().map(|h| (h.root, h.node)).collect();
        assert_eq!(found, [(0, 11), (1, 1)]);
    }
}
