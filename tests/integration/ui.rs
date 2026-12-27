//! Finding widgets through accessibility, and acting on them, against a real headless
//! desktop and the fixture app.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use gnome_desktop_mcp::desktop::{AppTarget, Condition, Desktop, DesktopOptions, Spot};
use gnome_desktop_mcp::input::{Button, TypeOptions};
use gnome_desktop_mcp::shell::Window;
use gnome_desktop_mcp::ui::geometry::Unknown;
use gnome_desktop_mcp::ui::{Element, FindOptions, Limits, Query, Target};
use rustix::process::{Pid, Signal, kill_process};
use serde_json::Value;

use crate::support::{Fixture, Stopped, WAIT, open, options, pid_of};

const EXTRAS: [(&str, &str); 1] = [("GDM_FIXTURE_EXTRAS", "1")];

fn query(role: Option<&str>, name: Option<&str>) -> Query {
    Query {
        role: role.map(Into::into),
        name: name.map(Into::into),
        ..Default::default()
    }
}

fn in_window(window_id: u64, role: &str, name: &str) -> Query {
    Query {
        window_id: Some(window_id),
        ..query(Some(role), Some(name))
    }
}

fn element(query: &Query) -> Spot {
    Spot::Element(Target::Query(query.clone()))
}

async fn find(desktop: &Desktop, query: &Query) -> Vec<Element> {
    desktop
        .ui_find(query, &FindOptions::default())
        .await
        .unwrap()
        .elements
}

async fn click(desktop: &Desktop, query: &Query) -> gnome_desktop_mcp::desktop::Clicked {
    desktop
        .click_spot(&element(query), Button::Left, 1, &[])
        .await
        .unwrap_or_else(|e| panic!("click {query:?}: {e}"))
}

/// Polls an async check until it returns something.
async fn eventually<T>(what: &str, mut check: impl AsyncFnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + WAIT;
    loop {
        if let Some(value) = check().await {
            return value;
        }
        assert!(
            Instant::now() < deadline,
            "timed out after {WAIT:?}: {what}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Waits until the text of the first element that matches is `expected`.
async fn wait_for_text(desktop: &Desktop, query: &Query, expected: &str) {
    let waited = desktop
        .wait_for(
            &Condition::ElementText {
                target: Target::Query(query.clone()),
                contains: expected.to_owned(),
            },
            Duration::from_secs(15),
        )
        .await
        .unwrap();
    assert!(
        waited.matched,
        "no element {query:?} with text {expected:?}"
    );
}

/// A window whose frame has not changed for half a second.
async fn settled_window(desktop: &Desktop, id: u64) -> Window {
    let mut last: Option<([i32; 4], Instant)> = None;
    eventually("the window to settle", async || {
        let window = desktop
            .windows()
            .await
            .unwrap()
            .into_iter()
            .find(|w| w.id == id)?;
        if window.frame[2] == 0 {
            return None;
        }
        match last {
            Some((frame, since)) if frame == window.frame => {
                (since.elapsed() >= Duration::from_millis(500)).then_some(window)
            }
            _ => {
                last = Some((window.frame, Instant::now()));
                None
            }
        }
    })
    .await
}

/// Drags a window by its title bar, then waits for the Shell to report where it is.
async fn move_window_by(desktop: &Desktop, window: &Window, dx: i32, dy: i32) -> Window {
    let [x, y, _, _] = window.frame;
    // Left of the title, where the header bar has nothing but empty space.
    let from = (f64::from(x + 100), f64::from(y + 15));
    desktop
        .input()
        .drag(
            from,
            (from.0 + f64::from(dx), from.1 + f64::from(dy)),
            Button::Left,
            Duration::from_millis(400),
        )
        .await
        .unwrap();
    let expected = [x + dx, y + dy];
    eventually("the window to arrive", async || {
        let moved = settled_window(desktop, window.id).await;
        (moved.frame[..2] == expected).then_some(moved)
    })
    .await
}

fn fixture_command() -> Vec<String> {
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixture/app.py");
    vec!["/usr/bin/python3".to_owned(), script.display().to_string()]
}

/// A fixture app of its own, with its own event log.
struct App {
    pid: u32,
    window: Window,
    log: PathBuf,
}

impl App {
    async fn start(desktop: &Desktop, tag: &str, env: &[(&str, &str)]) -> Self {
        let log = desktop.log_dir().join(format!("fixture-{tag}.jsonl"));
        let mut vars = vec![("GDM_FIXTURE_LOG".to_owned(), log.display().to_string())];
        vars.push(("GDM_FIXTURE_TITLE".to_owned(), tag.to_owned()));
        // One application each: with the same id, a second start joins the first process.
        let id = tag.replace(' ', "");
        vars.push((
            "GDM_FIXTURE_APP_ID".to_owned(),
            format!("dev.dusansimic.Fixture{id}"),
        ));
        vars.extend(env.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())));
        let launched = desktop
            .launch_app(&AppTarget::Command(fixture_command()), None, &vars)
            .await
            .unwrap();
        let window = launched.window.expect("the fixture opens a window");
        Self {
            pid: launched.pid,
            window: settled_window(desktop, window.id).await,
            log,
        }
    }

    fn events(&self, kind: &str) -> Vec<Value> {
        std::fs::read_to_string(&self.log)
            .unwrap_or_default()
            .lines()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .filter(|e| e["event"] == kind)
            .collect()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_button_is_found_by_name_after_the_window_moved_and_clicking_it_changes_the_label() {
    let desktop = open(options()).await;
    let fixture = Fixture::launch(&desktop).await;
    let button = query(Some("button"), Some("press me"));

    let before = find(&desktop, &button).await;
    assert_eq!(before.len(), 1, "{before:#?}");
    let first = &before[0];
    assert_eq!(first.window_id, Some(fixture.window.id));
    // The fixture measured its own button; the centre must be the same.
    let (cx, cy) = first.centre().expect("the button has a position");
    let (fx, fy) = fixture.center("button");
    assert!(
        (f64::from(cx) - fx).abs() <= 1.5 && (f64::from(cy) - fy).abs() <= 1.5,
        "found ({cx}, {cy}), the fixture says ({fx}, {fy})"
    );
    assert!(
        first.showing() && first.states.names().contains(&"enabled"),
        "{:?}",
        first.states
    );

    let moved = move_window_by(&desktop, &fixture.window, 120, 70).await;
    assert_ne!(moved.frame, fixture.window.frame);
    let after = find(&desktop, &button).await;
    let (ax, ay) = after[0].centre().unwrap();
    assert_eq!(
        (ax - cx, ay - cy),
        (120, 70),
        "the rectangle follows the window"
    );

    // The button is clicked where it is now, and the app says that it was hit in the middle.
    let clicked = click(&desktop, &button).await;
    assert_eq!(clicked.at, (ax, ay));
    assert_eq!(clicked.element.unwrap().id, after[0].id);
    let press = fixture
        .wait_event("the click on the button", "click", 0, |e| {
            e["widget"] == "button" && e["button"] == 1
        })
        .await;
    let (w, h) = fixture.size("button");
    assert!(
        (press["x"].as_f64().unwrap() - w / 2.0).abs() <= 1.5,
        "{press}"
    );
    assert!(
        (press["y"].as_f64().unwrap() - h / 2.0).abs() <= 1.5,
        "{press}"
    );

    // The label changed, and the accessibility tree says so.
    let label = Query {
        role: Some("label".into()),
        ..Default::default()
    };
    wait_for_text(&desktop, &label, "clicked 1").await;
}

/// The element tree of a whole window, as text.
async fn dump(desktop: &Desktop, window_id: u64) -> (Vec<Element>, String) {
    let found = desktop
        .ui_find(
            &Query {
                window_id: Some(window_id),
                ..Default::default()
            },
            &FindOptions {
                include_hidden: true,
                limit: 100,
            },
        )
        .await
        .unwrap();
    let text = format!("{:#?}", found.elements);
    (found.elements, text)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn results_stop_at_the_limits_and_say_so() {
    let desktop = open(options()).await;
    let fixture = Fixture::launch_with(&desktop, &EXTRAS).await;
    let labels = query(Some("label"), None);

    // The list has a hundred rows. Few of them show; the rest are clipped by the scroll area.
    let shown = desktop
        .ui_find(&labels, &FindOptions::default())
        .await
        .unwrap();
    assert!(shown.elements.len() <= 20, "{}", shown.elements.len());
    assert!(shown.elements.iter().all(Element::showing));
    let all = desktop
        .ui_find(
            &labels,
            &FindOptions {
                include_hidden: true,
                limit: 100,
            },
        )
        .await
        .unwrap();
    assert!(
        all.elements.len() > shown.elements.len() && all.elements.len() >= 100,
        "{} showing of {}",
        shown.elements.len(),
        all.elements.len()
    );

    // A smaller limit truncates and says so.
    let few = desktop
        .ui_find(
            &labels,
            &FindOptions {
                include_hidden: true,
                limit: 5,
            },
        )
        .await
        .unwrap();
    assert_eq!(few.elements.len(), 5);
    assert!(few.truncated);
    assert!(!all.truncated || all.elements.len() == 100);

    // A budget of nodes and of depth stops the walk, and the result says which one.
    let ui = desktop.ui();
    let options = FindOptions::default();
    let nodes = ui
        .search(
            &labels,
            &options,
            &Limits {
                max_nodes: 15,
                ..Limits::default()
            },
        )
        .await
        .unwrap();
    assert!(nodes.limits_hit.contains(&"nodes"), "{nodes:?}");
    assert!(nodes.nodes_visited <= 15 + 24, "{}", nodes.nodes_visited);
    let depth = ui
        .search(
            &labels,
            &options,
            &Limits {
                max_depth: 2,
                ..Limits::default()
            },
        )
        .await
        .unwrap();
    assert!(depth.limits_hit.contains(&"depth"), "{depth:?}");
    assert!(depth.elements.len() < shown.elements.len(), "{depth:?}");

    // A normal search of the fixture, measured.
    let started = Instant::now();
    let full = desktop
        .ui_find(&query(Some("button"), None), &options)
        .await
        .unwrap();
    println!(
        "fixture search: {} ms in the call, {} ms reported, {} nodes, {} buttons",
        started.elapsed().as_millis(),
        full.elapsed.as_millis(),
        full.nodes_visited,
        full.elements.len()
    );
    assert!(full.limits_hit.is_empty() && full.timed_out.is_empty());
    assert!(
        full.elements
            .iter()
            .all(|e| e.window_id == Some(fixture.window.id))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_password_field_never_gives_its_text() {
    let desktop = open(options()).await;
    let fixture = Fixture::launch_with(&desktop, &EXTRAS).await;

    let found = find(&desktop, &query(Some("password text"), None)).await;
    assert_eq!(found.len(), 1, "{found:#?}");
    assert!(found[0].text_hidden);
    assert!(found[0].text.is_none());
    // Also by a text filter, and in a dump of the whole window.
    let by_text = desktop
        .ui_find(
            &Query {
                text: Some("s3cret".into()),
                ..Default::default()
            },
            &FindOptions {
                include_hidden: true,
                limit: 100,
            },
        )
        .await
        .unwrap();
    assert!(by_text.elements.is_empty(), "{:#?}", by_text.elements);
    let (_, text) = dump(&desktop, fixture.window.id).await;
    assert!(!text.contains("s3cret"), "the password is in the output");
    // The alias works too.
    assert_eq!(
        find(&desktop, &query(Some("password"), None)).await.len(),
        1
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_apps_are_told_apart_and_a_covered_button_is_not_clicked() {
    let desktop = open(options()).await;
    let one = App::start(&desktop, "app one", &[]).await;
    let two = App::start(&desktop, "app two", &[]).await;
    let button = |window: &App| in_window(window.window.id, "button", "press me");

    // The same query finds one button in each window, and a query for both is ambiguous.
    for app in [&one, &two] {
        let found = find(&desktop, &button(app)).await;
        assert_eq!(found.len(), 1, "{found:#?}");
        assert_eq!(found[0].window_id, Some(app.window.id));
    }
    let both = query(Some("button"), Some("press me"));
    assert_eq!(find(&desktop, &both).await.len(), 2);
    let error = desktop
        .click_spot(&element(&both), Button::Left, 1, &[])
        .await
        .unwrap_err();
    assert_eq!(error.code(), "element_ambiguous", "{error}");
    assert!(error.to_string().contains("in window"), "{error}");
    assert!(one.events("click").is_empty() && two.events("click").is_empty());

    // The second window opened on top of the first and covers its button.
    let first = find(&desktop, &button(&one)).await.remove(0);
    let (cx, cy) = first.centre().unwrap();
    let [x, y, w, h] = two.window.frame;
    assert!(
        (x..x + w).contains(&cx) && (y..y + h).contains(&cy),
        "the windows do not overlap: {:?} {:?}",
        one.window.frame,
        two.window.frame
    );
    let error = desktop
        .click_spot(&element(&button(&one)), Button::Left, 1, &[])
        .await
        .unwrap_err();
    assert_eq!(error.code(), "element_not_clickable", "{error}");
    assert!(error.to_string().contains("covered"), "{error}");
    assert!(one.events("click").is_empty());

    // Raised, the button can be clicked.
    desktop.activate_window(one.window.id).await.unwrap();
    eventually("the first window on top", async || {
        let windows = desktop.windows().await.unwrap();
        (windows.last()?.id == one.window.id).then_some(())
    })
    .await;
    click(&desktop, &button(&one)).await;
    eventually("the click in the first app", async || {
        (one.events("click").len() == 1).then_some(())
    })
    .await;
    assert!(two.events("click").is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn windows_that_look_the_same_are_reported_as_ambiguous() {
    let desktop = open(options()).await;
    let app = App::start(&desktop, "twins", &[("GDM_FIXTURE_WINDOWS", "2")]).await;
    eventually("both windows", async || {
        let windows = desktop.windows().await.unwrap();
        let twins: Vec<_> = windows.iter().filter(|w| w.title == "twins").collect();
        (twins.len() == 2 && twins.iter().all(|w| w.frame[2] > 0)).then_some(())
    })
    .await;
    // Both settled.
    settled_window(&desktop, app.window.id).await;

    let found = find(&desktop, &query(Some("button"), Some("press me"))).await;
    assert_eq!(found.len(), 2, "{found:#?}");
    for element in &found {
        assert_eq!(
            element.rect,
            Err(Unknown::AmbiguousWindow),
            "never a guessed position: {element:#?}"
        );
        assert!(element.centre().is_none());
    }
    let error = desktop
        .click_spot(
            &element(&query(Some("button"), Some("press me"))),
            Button::Left,
            1,
            &[],
        )
        .await
        .unwrap_err();
    // Two elements match, and neither has a position.
    assert_eq!(error.code(), "element_ambiguous", "{error}");
    assert!(app.events("click").is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_search_still_works_while_another_app_hangs() {
    let desktop = open(options()).await;
    let healthy = App::start(&desktop, "healthy", &[]).await;
    let hung = App::start(&desktop, "hung", &[]).await;
    let limits = Limits {
        app_timeout: Duration::from_millis(1500),
        ..Limits::default()
    };
    let button = query(Some("button"), Some("press me"));
    let options = FindOptions::default();

    let stopped = Stopped::new(hung.pid);
    // A search in the window of the healthy app does not wait for the other app.
    let started = Instant::now();
    let scoped = desktop
        .ui()
        .search(
            &Query {
                window_id: Some(healthy.window.id),
                ..button.clone()
            },
            &options,
            &limits,
        )
        .await
        .unwrap();
    let scoped_time = started.elapsed();
    assert_eq!(scoped.elements.len(), 1, "{scoped:#?}");
    assert!(scoped.timed_out.is_empty());
    assert!(scoped_time < Duration::from_millis(1000), "{scoped_time:?}");

    // A search of the desktop reports the app that did not answer, and has the rest.
    let started = Instant::now();
    let wide = desktop
        .ui()
        .search(&button, &options, &limits)
        .await
        .unwrap();
    let wide_time = started.elapsed();
    println!("hung app: scoped {scoped_time:?}, whole desktop {wide_time:?}");
    assert_eq!(wide.elements.len(), 1, "{wide:#?}");
    assert_eq!(wide.elements[0].window_id, Some(healthy.window.id));
    assert_eq!(wide.timed_out.len(), 1, "{wide:#?}");
    assert_eq!(wide.timed_out[0].pid, hung.pid);
    assert_eq!(wide.timed_out[0].window_ids, vec![hung.window.id]);
    assert!(wide_time < Duration::from_secs(4), "{wide_time:?}");

    // The healthy app can still be raised and clicked.
    desktop.activate_window(healthy.window.id).await.unwrap();
    eventually("the healthy window on top", async || {
        let windows = desktop.windows().await.unwrap();
        (windows.last()?.id == healthy.window.id).then_some(())
    })
    .await;
    click(
        &desktop,
        &in_window(healthy.window.id, "button", "press me"),
    )
    .await;
    drop(stopped);

    // Continued, the app answers again.
    let again = eventually("the app to answer again", async || {
        let found = desktop.ui().search(&button, &options, &limits).await.ok()?;
        (found.timed_out.is_empty() && found.elements.len() == 2).then_some(found)
    })
    .await;
    assert_eq!(again.elements.len(), 2);
}

/// Waits until an element that matches shows, and returns it.
async fn appears(desktop: &Desktop, query: &Query) -> Element {
    let waited = desktop
        .wait_for(
            &Condition::ElementAppears(query.clone()),
            Duration::from_secs(15),
        )
        .await
        .unwrap();
    assert!(waited.matched, "{query:?} never showed");
    waited.element.expect("a matching element")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn menu_items_and_popover_widgets_are_found_and_clicked() {
    let desktop = open(options()).await;
    let fixture = Fixture::launch_with(&desktop, &EXTRAS).await;

    // A popover menu.
    click(&desktop, &query(Some("toggle button"), Some("menu"))).await;
    // GTK 4 gives the items of a popover menu no accessible name, so they are found by role,
    // in the order of the menu, and used by id.
    let items = query(Some("menu item"), None);
    appears(&desktop, &items).await;
    let items = find(&desktop, &items).await;
    assert_eq!(items.len(), 2, "{items:#?}");
    let item = items[0].clone();
    let popup = item.surface.expect("a popup surface");
    assert_ne!(Some(popup), item.window_id, "{item:#?}");
    assert_eq!(item.window_id, Some(fixture.window.id));
    let windows = desktop.windows().await.unwrap();
    let popup_window = windows
        .iter()
        .find(|w| w.id == popup)
        .expect("popup window");
    let (cx, cy) = item.centre().expect("the item has a position");
    let [x, y, w, h] = popup_window.frame;
    assert!(
        (x..x + w).contains(&cx) && (y..y + h).contains(&cy),
        "{cx},{cy} not in the popup {:?}: {item:#?}",
        popup_window.frame
    );
    let by_id = Spot::Element(Target::Id(item.id.clone()));
    let clicked = desktop
        .click_spot(&by_id, Button::Left, 1, &[])
        .await
        .unwrap();
    assert_eq!(Some(clicked.at), item.centre());
    fixture
        .wait_event("the menu item", "menu", 0, |e| e["item"] == "first")
        .await;
    wait_for_text(&desktop, &query(Some("label"), None), "menu first").await;

    // A popover with a widget of its own.
    click(&desktop, &query(Some("toggle button"), Some("popover"))).await;
    // GTK names the button that opens a popover after the widgets in it as well, so two
    // buttons match; the one in the popup is on its own surface.
    let inside = query(Some("button"), Some("inside popover"));
    appears(&desktop, &inside).await;
    let found = find(&desktop, &inside).await;
    let inside = found
        .iter()
        .find(|e| e.surface != e.window_id)
        .unwrap_or_else(|| panic!("no button in the popup: {found:#?}"));
    assert_eq!(inside.window_id, Some(fixture.window.id));
    let by_id = Spot::Element(Target::Id(inside.id.clone()));
    let clicked = desktop
        .click_spot(&by_id, Button::Left, 1, &[])
        .await
        .unwrap();
    assert_eq!(Some(clicked.at), inside.centre());
    fixture
        .wait_event("the popover button", "popover-click", 0, |_| true)
        .await;
}

/// Positions of elements must come out in logical pixels, whatever the scale.
async fn check_scale(scale: f64, mode: (u32, u32)) {
    let desktop = open(DesktopOptions {
        monitors: vec![mode],
        scale,
        ..options()
    })
    .await;
    let fixture = Fixture::launch_with(&desktop, &EXTRAS).await;
    let button = query(Some("button"), Some("press me"));
    let found = find(&desktop, &button).await;
    assert_eq!(found.len(), 1, "scale {scale}: {found:#?}");
    let (cx, cy) = found[0].centre().unwrap();
    let (fx, fy) = fixture.center("button");
    assert!(
        (f64::from(cx) - fx).abs() <= 1.5 && (f64::from(cy) - fy).abs() <= 1.5,
        "scale {scale}: found ({cx}, {cy}), the fixture says ({fx}, {fy})"
    );
    click(&desktop, &button).await;
    let press = fixture
        .wait_event("the click", "click", 0, |e| e["widget"] == "button")
        .await;
    let (w, h) = fixture.size("button");
    assert!(
        (press["x"].as_f64().unwrap() - w / 2.0).abs() <= 1.5
            && (press["y"].as_f64().unwrap() - h / 2.0).abs() <= 1.5,
        "scale {scale}: {press}"
    );

    // A popup is placed right too.
    click(&desktop, &query(Some("toggle button"), Some("menu"))).await;
    let items = query(Some("menu item"), None);
    appears(&desktop, &items).await;
    let items = find(&desktop, &items).await;
    assert_eq!(items.len(), 2, "scale {scale}: {items:#?}");
    let by_id = Spot::Element(Target::Id(items[1].id.clone()));
    desktop
        .click_spot(&by_id, Button::Left, 1, &[])
        .await
        .unwrap();
    fixture
        .wait_event("the menu item", "menu", 0, |e| e["item"] == "second")
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn elements_are_placed_right_at_scale_two() {
    check_scale(2.0, (2560, 1600)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn elements_are_placed_right_at_scale_one_and_a_half() {
    check_scale(1.5, (1920, 1200)).await;
}

async fn wait(
    desktop: &Desktop,
    condition: Condition,
    timeout: Duration,
) -> gnome_desktop_mcp::desktop::Waited {
    desktop.wait_for(&condition, timeout).await.unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wait_for_sees_elements_come_and_go_and_text_change() {
    let desktop = open(options()).await;
    let fixture = Fixture::launch_with(&desktop, &EXTRAS).await;
    let spawned = query(Some("label"), Some("spawned label"));
    let target = Target::Query(spawned.clone());

    // Not there yet: the wait ends at its timeout, which is a normal result.
    let started = Instant::now();
    let missed = wait(
        &desktop,
        Condition::ElementAppears(spawned.clone()),
        Duration::from_millis(600),
    )
    .await;
    assert!(!missed.matched && missed.element.is_none());
    assert!(started.elapsed() >= Duration::from_millis(600));
    // Gone already, so that matches at once.
    assert!(
        wait(
            &desktop,
            Condition::ElementGone(target.clone()),
            Duration::from_secs(5)
        )
        .await
        .matched
    );

    // The button makes the label show after about 700 ms and removes it after 1.5 s.
    click(&desktop, &query(Some("button"), Some("spawn label"))).await;
    let shown = wait(
        &desktop,
        Condition::ElementAppears(spawned.clone()),
        Duration::from_secs(10),
    )
    .await;
    assert!(shown.matched);
    let label = shown.element.expect("the element that appeared");
    assert_eq!(label.name, "Spawned label");
    assert_eq!(label.window_id, Some(fixture.window.id));
    let text = wait(
        &desktop,
        Condition::ElementText {
            target: Target::Id(label.id.clone()),
            contains: "SPAWNED".into(),
        },
        Duration::from_millis(500),
    )
    .await;
    assert!(text.matched, "the text is not matched ignoring case");
    let gone = wait(
        &desktop,
        Condition::ElementGone(Target::Id(label.id.clone())),
        Duration::from_secs(10),
    )
    .await;
    assert!(gone.matched, "the label never went away");
    fixture
        .wait_event("the label removed", "spawn", 1, |e| e["shown"] == false)
        .await;

    // An id of an element that is gone is not a lost query: it says so.
    let error = desktop
        .click_spot(
            &Spot::Element(Target::Id(label.id.clone())),
            Button::Left,
            1,
            &[],
        )
        .await
        .unwrap_err();
    assert_eq!(error.code(), "element_gone", "{error}");

    // Text: waits for the click to change the label.
    let status = Target::Query(query(Some("label"), Some("idle")));
    let still = wait(
        &desktop,
        Condition::ElementText {
            target: status.clone(),
            contains: "clicked".into(),
        },
        Duration::from_millis(500),
    )
    .await;
    assert!(!still.matched);
    click(&desktop, &query(Some("button"), Some("press me"))).await;
    let changed = wait(
        &desktop,
        Condition::ElementText {
            target: Target::Query(query(Some("label"), None)),
            contains: "Clicked 1".into(),
        },
        Duration::from_secs(10),
    )
    .await;
    assert!(changed.matched);
    assert!(
        changed
            .element
            .unwrap()
            .text
            .unwrap()
            .text
            .contains("clicked 1")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wait_for_sees_a_window_go() {
    let desktop = open(options()).await;
    let keeper = App::start(&desktop, "keeper", &[]).await;
    let goner = App::start(&desktop, "goner", &[]).await;

    let alive = wait(
        &desktop,
        Condition::WindowGone {
            window_id: goner.window.id,
        },
        Duration::from_millis(500),
    )
    .await;
    assert!(!alive.matched);

    // Only a process that this test started gets the signal.
    kill_process(pid_of(goner.pid), Signal::TERM).unwrap();
    let gone = wait(
        &desktop,
        Condition::WindowGone {
            window_id: goner.window.id,
        },
        Duration::from_secs(10),
    )
    .await;
    assert!(gone.matched);
    // The other window is still there, and so is a window that never was.
    assert!(
        !wait(
            &desktop,
            Condition::WindowGone {
                window_id: keeper.window.id
            },
            Duration::from_millis(300)
        )
        .await
        .matched
    );
    assert!(
        wait(
            &desktop,
            Condition::WindowGone { window_id: 12345 },
            Duration::from_secs(1)
        )
        .await
        .matched
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn elements_that_cannot_be_used_say_why() {
    let desktop = open(options()).await;
    let _fixture = Fixture::launch(&desktop).await;

    let nothing = query(Some("button"), Some("no such button"));
    let error = desktop
        .click_spot(&element(&nothing), Button::Left, 1, &[])
        .await
        .unwrap_err();
    assert_eq!(error.code(), "element_not_found", "{error}");
    assert!(error.to_string().contains("no such button"), "{error}");

    // A row of the list that is scrolled out of sight exists, and is not showing.
    let row = Query {
        role: Some("label".into()),
        text: Some("row 90".into()),
        ..Default::default()
    };
    assert!(find(&desktop, &row).await.is_empty());
    let hidden = desktop
        .ui_find(
            &row,
            &FindOptions {
                include_hidden: true,
                limit: 5,
            },
        )
        .await
        .unwrap()
        .elements;
    assert_eq!(hidden.len(), 1, "{hidden:#?}");
    assert!(!hidden[0].showing());
    let error = desktop
        .click_spot(
            &Spot::Element(Target::Id(hidden[0].id.clone())),
            Button::Left,
            1,
            &[],
        )
        .await
        .unwrap_err();
    assert_eq!(error.code(), "element_not_clickable", "{error}");
    assert!(error.to_string().contains("not showing"), "{error}");

    // A query without any filter is refused before anything is searched.
    let error = desktop
        .ui_find(&Query::default(), &FindOptions::default())
        .await
        .unwrap_err();
    assert_eq!(error.code(), "invalid_argument", "{error}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn waits_stop_when_dropped_and_when_the_desktop_dies() {
    let desktop = open(options()).await;
    let _fixture = Fixture::launch(&desktop).await;
    let never = Condition::ElementAppears(query(Some("button"), Some("never there")));

    // Dropping the future ends the wait at once, and the desktop is still fine.
    let started = Instant::now();
    let outcome = tokio::time::timeout(
        Duration::from_millis(700),
        desktop.wait_for(&never, Duration::from_secs(25)),
    )
    .await;
    assert!(outcome.is_err(), "the wait ended on its own");
    assert!(started.elapsed() < Duration::from_secs(3));
    assert_eq!(
        find(&desktop, &query(Some("button"), Some("press me")))
            .await
            .len(),
        1
    );

    // When the shell dies, a wait in progress ends with `desktop_closed`.
    let pid = Pid::from_raw(i32::try_from(desktop.shell_pid().unwrap()).unwrap()).unwrap();
    let (outcome, ()) = tokio::join!(
        tokio::time::timeout(
            Duration::from_secs(15),
            desktop.wait_for(&never, Duration::from_secs(25))
        ),
        async {
            tokio::time::sleep(Duration::from_millis(500)).await;
            kill_process(pid, Signal::KILL).unwrap();
        }
    );
    let error = outcome
        .expect("a wait on a dead desktop must end")
        .unwrap_err();
    assert_eq!(error.code(), "desktop_closed", "{error}");
    let error = desktop
        .ui_find(&query(Some("button"), None), &FindOptions::default())
        .await
        .unwrap_err();
    assert_eq!(error.code(), "desktop_closed", "{error}");
    desktop.close().await.assert_clean();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn text_editor_is_searched_in_good_time() {
    let desktop = open(options()).await;
    let launched = desktop
        .launch_app(&AppTarget::Id("org.gnome.TextEditor".into()), None, &[])
        .await
        .unwrap();
    let window = launched.window.expect("Text Editor opens a window");
    let window = settled_window(&desktop, window.id).await;

    // The document has the focus in a text field; type into it and read it back.
    let field = Query {
        window_id: Some(window.id),
        role: Some("text".into()),
        ..Default::default()
    };
    let found = eventually("the editor's text field", async || {
        let found = desktop
            .ui()
            .search(&field, &FindOptions::default(), &Limits::default())
            .await
            .ok()?;
        (!found.elements.is_empty()).then_some(found)
    })
    .await;
    println!(
        "text editor: {} ms, {} nodes, {} text fields, limits hit {:?}",
        found.elapsed.as_millis(),
        found.nodes_visited,
        found.elements.len(),
        found.limits_hit
    );
    assert!(found.limits_hit.is_empty(), "{:?}", found.limits_hit);
    assert!(found.timed_out.is_empty());
    // Everything in the window, with no filter but the window: the worst case.
    let all = desktop
        .ui()
        .search(
            &Query {
                window_id: Some(window.id),
                ..Default::default()
            },
            &FindOptions {
                include_hidden: true,
                limit: 100,
            },
            &Limits::default(),
        )
        .await
        .unwrap();
    println!(
        "text editor, whole tree: {} ms, {} nodes, {} elements, limits hit {:?}",
        all.elapsed.as_millis(),
        all.nodes_visited,
        all.elements.len(),
        all.limits_hit
    );
    assert!(all.elapsed < Duration::from_secs(5));

    // The editor is editable and shows; typing into it changes the text that is found.
    let editor = &found.elements[0];
    assert!(editor.states.names().contains(&"editable"), "{editor:#?}");
    desktop
        .input()
        .type_text("Zdravo, svete", TypeOptions::default())
        .await
        .unwrap();
    let typed = wait(
        &desktop,
        Condition::ElementText {
            target: Target::Query(field.clone()),
            contains: "zdravo, svete".into(),
        },
        Duration::from_secs(10),
    )
    .await;
    assert!(typed.matched, "the typed text is not in the field");
}
