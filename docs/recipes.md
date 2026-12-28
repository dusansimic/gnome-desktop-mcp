# Recipes

A recipe is a YAML file that lists steps on a clock. The program plays the steps on a private desktop at the planned times. Use a recipe when you want the same actions many times, at exact times, without an agent.

**A recipe can start any program as your user. Run only recipes that you trust.** Read a recipe from another person before you run it, in the same way as you read a shell script.

## Run a recipe

```
gnome-desktop-mcp validate recipe.yaml
gnome-desktop-mcp run recipe.yaml --var message=Hello --out /tmp/run-1
```

Agents use the tools `recipe_validate`, `recipe_run`, `recipe_status` and `recipe_cancel`. `recipe_run` returns a `run_id` at once. Follow the run with `recipe_status` (`wait` is up to 25 s). Stop it with `recipe_cancel`. See `examples/text-editor.yaml` for a real recipe.

## The file

```yaml
version: 1                      # the only version
name: editor-smoke              # letters, digits, . _ - ; used for the folder name
desktop: { mode: isolated, size: 1280x800 }
vars: { message: "Zdravo, svete" }
every: 500ms                    # gap between two steps (default 500ms)
repeat: { times: 3, every: 20s }
record: true                    # record the whole run
steps:
  - launch: { app_id: org.gnome.TextEditor }
  - wait_for: { window: { app_id: org.gnome.TextEditor }, timeout: 10s }
  - type: "${message}"
  - press: ctrl+a
    after: 1s
  - screenshot: selected
    at: 8s
  - assert: { element: { role: text, contains: "${message}" } }
```

The program refuses unknown keys everywhere. It checks the whole file before it starts anything, and it reports all problems at once, each with the step number, the key, and the line and column.

| Top-level key | Meaning |
| --- | --- |
| `version` | Must be `1`. |
| `name` | Name of the recipe. Safe as a folder name. No variables. |
| `desktop` | `mode` (`isolated` or `live`, see [Live recipes](#live-recipes)), `size` (`WIDTHxHEIGHT`), `scale`, `layouts`, `env`, `notifications`. Same as `desktop_open`. |
| `vars` | Variables with default values. |
| `every` | Default gap between the starts of two steps. |
| `repeat` | `times` and `every`. `every` is the gap between the starts of two repeats. It is needed when `times` is more than 1. |
| `record` | `true` records the whole run to `recording.webm`. |
| `steps` | The steps. |

Durations are a number and a unit: `500ms`, `1s`, `1.5s`, `2m`, `1h`. The unit is required.

## Steps

A step has one action key, and optional `after`, `at`, `on_late`, `continue_on_error` and `name`.

| Action | Body | Calls |
| --- | --- | --- |
| `launch` | `app_id` or `command` (a list), `cwd`, `env` | `app_launch` |
| `activate` | A window title, or `{title, app_id}` | `window_activate` |
| `move` | `x`, `y` or `element`; `duration` | `pointer_move` |
| `click` | `x`, `y` or `element`; `button`, `count`, `modifiers` | `pointer_click` |
| `drag` | `from`, `to` (each `x`, `y` or `element`); `button`, `duration` | `pointer_drag` |
| `scroll` | `x`, `y` or `element` (optional); `dx`, `dy`, `unit` | `pointer_scroll` |
| `type` | Text, or `{text, method, terminal}` | `type_text` |
| `press` | A key or chord, such as `ctrl+shift+s` | `press_key` |
| `screenshot` | A name, or `{name, window, region, full, settle}` | `screenshot` |
| `record_start` | `fps`, `max_duration` | `record_start` |
| `record_stop` | Nothing | `record_stop` |
| `wait_for` | `window`, `element` or `still`; `gone`, `timeout` | `wait_for` |
| `assert` | The same as `wait_for` | `wait_for`, but a timeout fails the step |
| `sleep` | A duration | Nothing |

- A point is `{x, y}` in logical pixels of the desktop of the recipe. A point outside that desktop is a problem.
- An element is `{role, name, text}` (parts of the strings, ignoring case). It is looked up again each time the step runs. In `wait_for` and `assert`, `contains` takes the place of `text` and waits for the text of an element. `gone: true` waits until a window or an element is gone.
- Recipes use the primary monitor. They do not take a `window_id` or an element `id`, because these change from run to run.
- `wait_for` waits 10 s by default and `assert` 5 s. The longest is 25 s. A `wait_for` that times out fails the step with `timeout`. An `assert` fails it with `assertion_failed`.
- `record_start` and `record_stop` must be in pairs in the file. They cannot be combined with `record: true`.

## Variables

Write `${name}` in any string value. Write `$${` for a literal `${`.

- Declare every variable in `vars`. A name with the value `null` has no default, and the caller must give it a value.
- The caller overrides the file: `--var name=value` (repeatable) or the `vars` argument of the tools.
- A variable that is used but has no value is a problem. A variable that the caller gives but the file does not declare is a problem too.
- The program replaces variables after it has read the YAML, in string values only. A value is inserted as it is. It is never read as YAML, so a value cannot add a key or a step. Numbers and durations can come from variables too (`x: "${left}"`).
- Keys, `name` and screenshot names take no variables.

## Timing

All times use a monotonic clock. The program computes each start from the planned time, and never from "now", so small delays do not add up.

1. The first step is planned at the start of the repeat, or at its `after`.
2. `after` counts from the planned start of the previous step. After `launch`, `wait_for` and `assert`, it counts from the moment that step ended, because such a step has no fixed length. After `sleep`, it counts from the planned end of the sleep. (This is a choice of this program.)
3. With no `after` or `at`, the gap is `every` (500 ms by default).
4. `at` counts from the start of the current repeat. A step has `at` or `after`, never both.
5. A step is late if it starts more than 100 ms after its planned time. `on_late: run` (default) runs it anyway. `skip` does not run it. `fail` fails the run. Every step reports `late_ms`.
6. A repeat starts at `repeat.every` times its number. If the repeat before it is still running, the next one starts as soon as that one ends. Repeats never overlap.

A small example. The steps use `every: 1s`:

```yaml
steps:
  - launch: { app_id: org.gnome.TextEditor }   # planned at 0 ms; ends at, say, 2300 ms
  - press: ctrl+n                              # 1000 ms after the end of the launch: 3300 ms
  - press: ctrl+w                              # 4300 ms: 1 s after the planned start of the step before
  - screenshot: end
    at: 10s                                    # 10000 ms after the start of the repeat
```

`recipe_validate` and `gnome-desktop-mcp validate` show this plan. A step after a wait is shown relative to the end of the wait.

A step with `at` must not be planned before the end of the step before it. This is a problem when the file is checked.

## Live recipes

`desktop: { mode: live }` makes a recipe act on your **real desktop**: the session that you are logged in to. Read the risks in the [README](../README.md#live-mode) first.

```yaml
version: 1
name: live-note
desktop: { mode: live }
steps:
  - move: { x: 400, y: 300 }
  - click: {}
```

- Only the user can allow it. `gnome-desktop-mcp run` and `validate` need their own `--allow-live`. The recipe tools (`recipe_validate`, `recipe_run`) accept a live recipe only if the server started with `serve --allow-live`. Without the flag, the check reports a problem and nothing starts. An agent cannot add the flag.
- A live recipe takes no `size`, `scale`, `layouts`, `env` or `notifications`. Those describe a new desktop, and the check reports them as problems.
- The program cannot know your monitors when it checks the file, so it does not check that a point lies inside a monitor. A wrong point shows as an `out_of_bounds` error when the step runs. Points count from the top left corner of the whole layout, over all monitors.
- The recipe lets go of the desktop at the end. It does not close your session or your apps. Apps that a `launch` step starts keep running.
- If you press stop in the top bar, or lock the screen, the run ends at once. The result has status `error` and the error `desktop_closed` (or `desktop_locked`). A recipe never reconnects.
- If you move a monitor or change a scale during a run, the next step that aims fails with `monitors_changed`.
- Do not use the mouse or keyboard while a live recipe runs. Your input and the recipe share the same pointer.

## Failures and cancel

If a step fails, the run stops. The program lets go of every key and button, takes a screenshot (`failure.png`) and reports the step number and the error code. A step with `continue_on_error: true` does not stop the run. The failure is in the result, and counted in `ignored_failures`.

A cancel (`recipe_cancel`, Ctrl+C, closing the desktop, or a stop of the server) ends the run at once, also in the middle of a drag or a wait. No key or button stays down. The recording is finished. One exception to "at once": if a paste has pressed its key, the run first waits until the app has read the text (at most 5 s), so that the app does not paste the old clipboard.

While a recipe runs on a desktop, the tools that act on it (`app_launch`, `window_activate`, `pointer_*`, `type_text`, `press_key`, `record_*`) return `desktop_busy`. The tools that only read still work: `desktop_status`, `screenshot`, `pointer_position`, `ui_find`, `wait_for`. `desktop_close` cancels the recipe first. A desktop that the recipe opened itself is closed when the run ends, on every path.

## Results

Each run writes a folder with mode 0700. The default is `gnome-desktop-mcp/<name>-<timestamp>-<id>/` in your Videos folder. Use `--out DIR` (CLI) or `output_dir` (tool) for another folder. It must not contain a former run.

| File | Content |
| --- | --- |
| `result.json` | The result. |
| `r<repeat>-s<step>-<name>.png` | Screenshots of steps. |
| `r<repeat>-s<step>-recording.webm` | Recordings of `record_start` steps. |
| `recording.webm` | The recording of the whole run (`record: true`). |
| `failure.png` | The screen after a failure. |

`result.json` has the status (`passed`, `failed`, `cancelled`, `error`), the versions, the times, and one record for each step: `step`, `repeat`, `action`, `planned_ms`, `started_ms`, `ended_ms`, `late_ms`, `status`, `error` (code and message) and `files`. Times are in milliseconds from the start of the run. The file never holds typed text or the value of a variable: it gives the number of characters instead. Messages do not quote window titles, element names or keys.

## Exit codes of `run`

| Code | Meaning |
| --- | --- |
| 0 | The recipe passed. |
| 1 | A step failed, or the run could not finish its work. |
| 2 | The recipe is not valid, or the usage is wrong. |
| 130 | Ctrl+C. The run was cancelled and cleaned up first. |
| 143 | SIGTERM. The same. |

Progress goes to stderr, one line for each step. The result goes to stdout. With `--json`, stdout is the content of `result.json`.

## A daily run with systemd

`~/.config/systemd/user/editor-smoke.service`:

```ini
[Unit]
Description=Run the editor recipe

[Service]
Type=oneshot
ExecStart=%h/.cargo/bin/gnome-desktop-mcp run %h/recipes/editor.yaml
```

Without `--out`, each run gets a new folder in your Videos folder, so runs never meet. `~/.config/systemd/user/editor-smoke.timer`:

```ini
[Unit]
Description=Run the editor recipe every day

[Timer]
OnCalendar=daily
Persistent=true

[Install]
WantedBy=timers.target
```

Start it with `systemctl --user enable --now editor-smoke.timer`. A user service needs PipeWire and the session of the user. Run `gnome-desktop-mcp doctor` first. A failed recipe makes the service fail, so `systemctl --user status editor-smoke.service` shows it.

## Limits

| Limit | Value |
| --- | --- |
| File size | 1 MiB |
| Steps in a file | 500 |
| Repeats | 1000 |
| Steps in a whole run (steps times repeats) | 10 000 |
| `after`, `at`, `every`, `sleep`, `repeat.every` | 1 h |
| Planned length of a run (without waits) | 1 h |
| `move` and `drag` duration | 30 s |
| `wait_for` and `assert` timeout | 25 s |
| Text of one `type` step | 10 000 characters |
| `record_start` `max_duration` | 1 h (default 10 min) |
| Finished runs that a server remembers | 16 |
