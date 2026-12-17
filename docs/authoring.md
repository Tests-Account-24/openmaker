# Agent authoring of FileMaker solutions

`om-author` lets a program — typically an AI coding agent — develop a
FileMaker solution through structured commands instead of driving the
desktop UI: inspect a hosted file's metadata, fetch a script as editable
text, validate and plan an edit against the file's names, and apply it with
conflict protection, reading the result back over a new connection; plan
and add a field to a table, add a layout, and place a field on a layout,
the same way;
run a script on the host to see what an edit does; and find where a design
object is used, which references name a target not found among the
objects read, which objects no reference was found for, and a script's
call chain, as findings about what was read
([Design analysis](#design-analysis)). The same service
(`om_author::Service`) answers a command-line tool and an MCP server; both
print the same versioned JSON.

In files hosted by **OpenMaker Server**, this version edits **script
steps**; adds **stored fields** (text, number, date, time or timestamp) to
existing tables; adds, duplicates and deletes **Form layouts** and changes
their Layout Setup, width and parts; **places fields** (an edit box, with
an optional text label), texts and portals, moves, resizes and deletes
objects, and changes a field's control and a text's words; changes a
**custom value list's values**; and **runs scripts** on the host with
Perform Script on Server. `create-file` makes a blank file on this
computer without a connection. On FileMaker Server 26, a [Full Access]
account can replace an existing script's steps through the native save.
See [Limits](#limits).

## Quickstart

1. [Host a copy of your `.fmp12` file on OpenMaker Server](development.md#hosting-a-file-and-opening-it).
   For design edits, use a password-protected account in the hosted file's
   built-in Full Access privilege set. OpenMaker Server requires no FileMaker
   client license.
2. From the OpenMaker checkout on Linux or macOS, run the setup script with
   Rust and Python 3.8 or newer on `PATH`.

   ```sh
   ./tools/setup-om-author.sh
   ```

   It installs `om-author` in Cargo's `bin` directory, normally `~/.cargo/bin`,
   and prompts for the hosted file and account. For a self-signed OpenMaker
   Server, give the PEM certificate path printed when the server starts.
   The script creates the user config and stores prompted secrets in separate
   owner-only files. Run it in an interactive terminal for first-time setup.
   Running it again reuses an existing config.
3. Run the printed `capabilities` command to verify the hosted file opens and
   see what your account can do. Then run the printed Codex or Claude Code
   command to register the MCP server. With the default Cargo install path
   and user config, the commands are:

   ```sh
   "$HOME/.cargo/bin/om-author" capabilities
   AUTHOR_CONFIG=$("$HOME/.cargo/bin/om-author" config-path)
   codex mcp add openmaker -- "$HOME/.cargo/bin/om-author" --config "$AUTHOR_CONFIG" mcp
   claude mcp add --scope user openmaker -- "$HOME/.cargo/bin/om-author" --config "$AUTHOR_CONFIG" mcp
   ```

   In another MCP client, use the absolute path to `om-author` as the command,
   `--config`, the absolute config path and `mcp` as arguments, and stdio as
   the transport. Start or reload the agent
   and ask it to inspect the hosted file's tables using `openmaker_inspect`.
   `openmaker_commands` lists the available commands without connecting.

### Manual configuration

Build `om-author` with `cargo build --locked -p om-author` and use the binary
from `target/debug/` (with `.exe` on Windows). Run `om-author config-path` to
find the config path. It defaults to `$XDG_CONFIG_HOME/openmaker/author.json`
or `~/.config/openmaker/author.json` on Linux, to
`~/Library/Application Support/OpenMaker/author.json` on macOS, and to
`%APPDATA%\OpenMaker\author.json` on Windows. Use `--config PATH` or
`OPENMAKER_AUTHOR_CONFIG` to select a different file. For another hosted file,
pass the corresponding config path when registering the MCP server, for
example `om-author --config /path/to/another.json mcp`.

An example `author.json` for a local server on port 5003:

```json
{
  "host": "localhost",
  "file": "Tasks.fmp12",
  "account": "Admin",
  "password_file": "password",
  "ca_cert": "server-ca.pem"
}
```

Paths in JSON are relative to the config file unless absolute. Use the full
home directory path if needed, since JSON paths do not expand `~`. The password
file's first line is the file account password and may be empty. `ca_cert` is
optional when the server's certificate is already trusted. An optional
`license_file` points to a file with the FileMaker client license on its first
line. Keep the password and license files private to your OS account. To
rotate a password or license, edit the referenced file in place and restart
the MCP server. If you remove a config created by setup, remove the password
and license files it references as well.

CLI flags take precedence. With the default config, environment variables
override its settings. The password lookup order is `--password-file`,
`OPENMAKER_PASSWORD_FILE`, `OPENMAKER_PASSWORD`, then `password_file`.
With `--config` or `OPENMAKER_AUTHOR_CONFIG`, the selected file supplies the
host, port, file and account. Its credential and CA paths take precedence
over inherited environment variables. Environment credentials and CA paths
can fill gaps as long as the environment's target settings match the
connection. The same host and port check applies to the environment's
license settings and to
`OPENMAKER_CLIENT_CERT` and `OPENMAKER_CLIENT_KEY`. If the environment
specifies a different host or port, `om-author` generates a TLS client
identity in memory. A host or port override that changes the profile's
endpoint skips the config's credential and CA paths. A different file or
account also skips the config's password file.

For a FileMaker Server that requires a client license, the default lookup
order is `OPENMAKER_LICENSE_KEY`, the first line of `OPENMAKER_LICENSE_FILE`,
then `license_file` in the config. An empty `OPENMAKER_LICENSE_KEY` disables
the license. An empty `OPENMAKER_CA_CERT` uses the public roots alone with
the default config. For MCP, set `license_file` with an explicit config
path so the client can start the server without shell exports. That file
takes precedence over either environment license setting. The server checks
the key when opening the hosted file, where a missing or invalid key can
return `0x507c`.

## Commands (`openmaker.authoring/v1`)

A request is JSON:

```json
{"version": "openmaker.authoring/v1", "command": "plan",
 "params": {"script": "script:5@Tasks.fmp12", "source": "...", "expected_revision": "sha256:..."}}
```

and every response is one JSON object:

```json
{"version": "openmaker.authoring/v1", "command": "plan", "ok": true, "result": {...}}
{"version": "openmaker.authoring/v1", "command": "apply", "ok": false,
 "error": {"kind": "conflict", "message": "...", "details": {"current_revision": "sha256:..."}}}
```

| command | params | result |
|---------|--------|--------|
| `commands` | none | every command: `id`, `title`, `description`, `writes`, its `effect` (`reads`, `authors`, `runs`, `edits` or `creates`), `needs` (`nothing`, `file`, `grant`, with the `grant`: `script_steps`, `fields`, `layouts`, `new_layouts`, `layout_objects`, `object_deletion` or `texts`, `layout_copies` or `layout_deletion`, or `window`), the `operation` in `capabilities` that says whether it is available, `cli` and `mcp_tool` names, and `params` as JSON Schema. Needs no connection |
| `capabilities` | none | host product, the account, each operation with `available` and, when not, `kind` (`unsupported`, `permission_denied`) and `reason`; size limits |
| `inspect` | `include` (optional: `scripts`, `tables`, `occurrences`, `layouts`, `value_lists`, `data_sources`) | the file's own metadata, each object with a file-qualified `ref` and the id the file stores, and with `layouts` the `layouts_revision` `create_layout` names. A related file's value lists are that file's: inspect it. Never reads records |
| `get_script` | `script` or `script_name` | the script's summary and `revision`, its `source` text, each step (line, depth, step id and name, `fidelity`), what is carried opaquely, whether `apply` is available |
| `validate` | `script`/`script_name`, `source`, optional `expected_revision` | `valid`, step counts (kept, new, deleted) or `diagnostics` with line, step and text |
| `plan` | as `validate` | `base_revision`, `after_revision`, `changed`, `already_applied`, a unified `diff` of the canonical text, `after_source`, step counts. `native_save_unconfirmed` is true if the member already matches but the earlier native save cannot be verified. Writes nothing |
| `apply` | `script`/`script_name`, `source`, `expected_revision` (required), optional `expected_after_revision` | `status` (`applied`, `already_applied`, `unchanged`), `previous_revision`, `revision`, and `verified` from a new connection |
| `plan_field` | `table` or `table_name`, `name`, `type` (`text`, `number`, `date`, `time`, `timestamp`), optional `comment` and `expected_revision` | the table, `base_revision`, `already_applied`, the `field` (the reference and id the host would give it now, its definition and defaults), the catalog `changes`, whether `create` is available. Writes nothing |
| `create_field` | as `plan_field`, `expected_revision` required | `status` (`created`, `already_applied`), the `field` and its `ref`, `previous_revision`, `revision`, and `verified` from a new connection |
| `get_layout` | `layout` or `layout_name` | the layout's `revision`, occurrence and table, `width`, `parts`, each object (`ref`, key, kind, `frame`, place in the root `stacking`, parent, name, UUID; a field object's `field` and `control`; a label's `text`; a button's, segment's, grouped button's or popover button's `action`), the `root_stack` back to front, whether `place_field` is available. [Buttons on layouts](#buttons-on-layouts) |
| `plan_field_placement` | `layout`/`layout_name`, `field` or `field_name` (a field of the layout's table), `frame` (`left`, `top`, `width`, `height` in points), optional `label` (`text`, `frame`) and `expected_revision` | `base_revision`, `already_applied`, the `objects` with the keys the host would give them, the `part`, `stacking`, the objects it `overlaps`, the catalog `changes`, whether `place` is available. Writes nothing |
| `place_field` | as `plan_field_placement`, `expected_revision` required | `status` (`placed`, `already_applied`), the `objects` and their refs, `previous_revision`, `revision`, and `verified` from a new connection |
| `place_text` | `layout`/`layout_name`, `text` (one line), `frame` (`left`, `top`, `width`, `height` in points), `expected_revision` (get_layout's, required) | `status` (`placed`, `already_applied`), the `layout`, the text's `object` reference, `previous_revision`, `revision`, and `verified` from a new connection. [Texts on layouts](#texts-on-layouts) |
| `set_object_frames` | `layout`/`layout_name`, `objects` (each a `layout_object` reference and its new `frame`: `left`, `top`, `width`, `height` in points), `expected_revision` (get_layout's, required) | `status` (`moved`, `already_applied`), the `layout`, the `objects`, `previous_revision`, `revision`, and `verified` from a new connection. [Moving objects](#moving-objects) |
| `move_objects` | `layout`/`layout_name`, `objects` (one or more `layout_object` references), `dx` and `dy` in points, `expected_revision` (get_layout's, required) | The `set_object_frames` write result, or `unchanged` with the layout and revision if the effective offset is zero. [Moving objects](#moving-objects) |
| `arrange_objects` | `layout`/`layout_name`, `objects` (`layout_object` references: two or more, three to distribute), `arrangement` (`align_left_edges`, `align_vertical_centers`, `align_right_edges`, `align_top_edges`, `align_horizontal_centers`, `align_bottom_edges`, `distribute_horizontally`, `distribute_vertically`, `resize_to_smallest_width`, `resize_to_smallest_height`, `resize_to_smallest_width_and_height`, `resize_to_largest_width`, `resize_to_largest_height`, `resize_to_largest_width_and_height`), `expected_revision` (get_layout's, required) | `status` (`moved`, `already_applied`, `unchanged`) and the `arrangement`. A write returns `set_object_frames`'s result fields; an arrangement that changes nothing returns the `layout` and its `revision`. [Arranging objects](#arranging-objects) |
| `delete_objects` | `layout`/`layout_name`, `objects` (`layout_object` references), `expected_revision` (get_layout's, required) | `status` (`deleted`, `already_applied`), the `layout`, the `objects`, `previous_revision`, `revision`, and `verified` from a new connection. [Deleting objects](#deleting-objects) |
| `create_layout` | `name`, `occurrence` or `occurrence_name` (the table occurrence it shows records of), optional `layout`/`layout_name` (whose theme and width it takes), `expected_revision` (inspect's `layouts_revision`, required) | `status` (`created`, `already_applied`), the `layout` (`ref`, `id`, `name`), the `occurrence`, `previous_revision`, `revision`, and `verified` from a new connection. [New layouts](#new-layouts) |
| `duplicate_layout` | `layout`/`layout_name`, `expected_revision` (inspect's `layouts_revision`, required) | `status` (`created`, `already_applied`), the copy's `layout` (`ref`, `id`, `name`), the `source`, `previous_revision`, `revision`, and `verified` from a new connection. [Duplicating layouts](#duplicating-layouts) |
| `place_portal` | `layout`/`layout_name`, `occurrence`/`occurrence_name` (related to the layout's), `field_names` (1 to 20 of that occurrence's table), `rows` (1 to 100), `frame` (`left`, `top`, `width`, `height` in points), `expected_revision` (get_layout's, required) | `status` (`placed`, `already_applied`), the `layout`, the `portal`'s and its `fields`' references, `previous_revision`, `revision`, and `verified` from a new connection. [Portals on layouts](#portals-on-layouts) |
| `place_web_viewer` | `layout`/`layout_name`, `address` (calculation text), `options` (Web Viewer Setup's, by name, optional), `frame` (`left`, `top`, `width`, `height` in points), `expected_revision` (get_layout's, required) | `status` (`placed`, `already_applied`), the `layout`, the viewer's `object` reference, its `options` as stored, `previous_revision`, `revision`, and `verified` from a new connection. [Web viewers on layouts](#web-viewers-on-layouts) |
| `change_parts` | `layout`/`layout_name`, `expected_revision` (get_layout's, required), `action` (`add`, `delete`, `resize`), `part` (get_layout's part `id`, for `delete` and `resize`), `kind` (for `add`: `title_header`, `header`, `leading_grand_summary`, `body`, `trailing_grand_summary`, `footer`, `title_footer`, `top_navigation`, `bottom_navigation`), `height` (whole points, for `add` and `resize`) | `status` (`changed`, `already_applied`), the `layout`, its `parts` read back, `previous_revision`, `revision`, and `verified` from a new connection. [Parts](#parts) |
| `set_text` | `object` (get_layout's reference of a text or a field's label), `expected_revision` (get_layout's `revision`, required), `text` (one line of plain text) | `status` (`set`, `already_applied`), the `layout`, the `object`, the `text`, `previous_revision`, `revision`, and `verified` from a new connection. [Texts on layouts](#texts-on-layouts) |
| `set_part_options` | `layout` or `layout_name`, `expected_revision` (get_layout's `revision`, required), `part` (a part's `id` from get_layout: a body or a sub-summary), `options` (`page_break_before`, `restart_page_numbers`, `break_across_pages`, `discard_remainder`, each `true` or `false`; others keep their state), `page_break_after` (1 to 32,767, 0 for none), `sorted_by` (a leading sub-summary's field, of the layout's own table, as `field:TABLE.FIELD@File`) | `status` (`set`, `already_applied`), the `layout`, the `part`, its `options` and `page_break_after`, `previous_revision`, `revision`, and `verified` from a new connection. [Part options](#part-options) |
| `set_object_anchors` | `object` and `expected_revision` from get_layout, and `anchors` (one or more of `left`, `top`, `right`, `bottom`) | `status` (`set`, `already_applied`), `layout`, `object`, `anchors`, `previous_revision`, `revision` and `verified` from a fresh connection. [Autosizing anchors](#autosizing-anchors) |
| `set_field_control` | `object` (get_layout's field object reference), `expected_revision` (get_layout's `revision`, required), `control` (`edit_box`, `drop_down_list`, `pop_up_menu`, `checkbox_set`, `radio_button_set`, `drop_down_calendar`), `value_list` (get_value_lists' reference; required for the four list controls, left out to keep the object's) | `status` (`set`, `already_applied`), the `layout`, the `object`, the `control`, `previous_revision`, `revision`, and `verified` from a new connection. [Field controls](#field-controls) |
| `set_layout_width` | `layout`/`layout_name`, `expected_revision` (get_layout's `revision`, required), `width` (points) | `status` (`set`, `already_applied`), the `layout`, its `width`, `previous_revision`, `revision`, and `verified` from a new connection. [Layout width](#layout-width) |
| `layout_setup` | `layout`/`layout_name`, `expected_revision` (get_layout's `revision`, required), and any of `name`, `views` (some of `form`, `list`, `table`), `default_view`, `include_in_layout_menus`, `fixed_page_margins`, `page_margins` (`top`, `bottom`, `left`, `right` in points) | `status` (`set_up`, `already_applied`), the `layout`, its `name`, `views`, `default_view`, `include_in_layout_menus`, `fixed_page_margins` and the `page_margins` sent, `previous_revision`, `revision`, and `verified` from a new connection. [Layout Setup](#layout-setup) |
| `delete_layout` | `layout`/`layout_name`, `expected_revision` (inspect's `layouts_revision`, required) | `status` (`deleted`, `already_applied`), the `layout`, `previous_revision`, `revision`, and `verified` from a new connection. [Deleting layouts](#deleting-layouts) |
| `run_script` | `script`/`script_name`, optional `parameter` (text) and `expected_revision` | `status` (`completed`), the `script` and its `name`, the `revision` it ran at, `last_error` (the host's answer: the script's final Get ( LastError ), or its refusal) and `result` (the Exit Script text). [Running scripts](#running-scripts) |
| `list_choices` | `object` (a `layout_object` reference), `record` (the record's id) | the `object`, the `record`, the `value_list` and each item's `value` (what choosing it stores) and `label` (what the control shows), with dividers marked; or the reason the list cannot be read. Reads the records the list's values come from. [Value-list choices](#value-list-choices) |
| `choose_value_list_item` | as `list_choices`, and the item's `value` | always the typed error `unsupported` with `details.unavailable` = `no_window` in this version. [Value-list choices](#value-list-choices) |
| `enter_other_value` | as `list_choices`, and the `text` to enter | always the typed error `unsupported` with `details.unavailable` = `no_window` in this version: a pop-up menu's Other… (#869) needs a desktop window. [Value-list choices](#value-list-choices) |
| `get_value_list_values` | `value_list` (a reference from `get_value_lists`) | the list's `name`, its `values` in order (`-` a divider) and its `revision`; a list whose values come from a field is refused (`unsupported`). [Value lists](#value-lists) |
| `set_value_list_values` | `value_list`, `values` (one item each, `-` a divider, no item holding a return), `expected_revision` (get_value_list_values' `revision`, required) | `status` (`set`, `already_applied`), the `value_list`, its `values`, `previous_revision`, `revision`, and `verified` from a new connection. [Value lists](#value-lists) |
| `get_security` | none | the file's `accounts` (record `key` in hex, `name`, `guest`, `type`, `active`, `must_change_password`, `privilege_set` and its name), `privilege_sets` (`key`, `name`, `record_flags` in hex, `record_access` for the observed flags only, `password_days`, its `accounts` and `extended_privileges`) and `extended_privileges` (`key`, `keyword`, its `privilege_sets`); `null` for anything the host could not read; `editable` false with `not_editable_reason`. Never a password, hash or other credential. [Reading security](#reading-security) |
| `get_value_lists` | none | the file's value lists in display order (`om_data::value_lists`, the catalog File > Manage > Value Lists shows): each list's `ref`, `id`, `filemaker_id` (the id FileMaker shows), `name` and `source`: `custom` with its `values`; `field` with the `field`, `second_field`, `related_from` occurrence, `sort_by_second_field` and `show_second_field_only`; `external` with the stored `file_reference` and `list_key`, unresolved; `calculation`; or `unreadable` with the reason. Decoded lists add `sort_language` and `unknown_options`. `editable` is `false` and `read_only` gives the reason. Never reads records |
| `complete_calculation` | `text` (formula text), optional `cursor` (characters; default the end), `occurrence` or `occurrence_name` (the context; default the first occurrence), `limit` (default 50, at most 1000) | the `prefix` typed at the cursor, the characters it `replace`s, the `candidates` best first (`kind`, `name`, `label`, the text to `insert`, `selection_after`, a function's `category`, a field's `field` and `occurrence` refs), `total`, `truncated`, `refused` when nothing is completed, and each name source's availability. Reads metadata only. [Calculation name completion](#calculation-name-completion) |
| `create_file` | `path` (on this computer; `.fmp12` added when missing) | the new file's `path`, its `name` (the file name without the extension, also its table's and layout's), and the `account` (`Admin`) and `password` (empty) that open it. Makes a blank file as File > Create New... does ([docs/new-files.md](new-files.md)); never replaces a file (`duplicate_name`); a name the table or layout cannot have is `invalid_name`, a failed write `save_failed`, with nothing left. Needs no connection |
| `compare_designs` | `source`, `target` (paths on this computer), optional `base` (the copy both were made from) and `include_same` | `with_base`, the `design_revision_version`, `counts` (matched objects, those without a design revision, the matched objects that are `same` and those in which each part differs, conflicts, objects in one file only, possible matches), the `matched` objects that differ (all with `include_same`): `kind`, `id`, `table`, `catalog`, `name` and `target_name`, the `difference` (the parts that differ: `design`, `step_data`, `unidentified`, `data`, `derived`; none when the same), `source_revision` and `target_revision`, and with a base `base_revision`, `source_change`, `target_change`, `changed_by` and `conflict`; `only_in_source` and `only_in_target` (`presence`: `only`, `new` with `id_taken`, `deleted_in_other` with `changed`), and `possible_matches` (`agrees`: `id` or `name`) with `possible_matches_left_out`. Reads the files only; never content, passwords or edit tokens. [Comparing designs](#comparing-designs). Needs no connection |
| `find_uses` | `object` (a reference of any kind below) or one of `script_name`, `table_name`, `occurrence_name`, `layout_name`, `value_list_name`, `custom_function_name`, `data_source_name`, or `field_name` with `table` or `table_name`; optional `limit` (default 500, at most 100,000) | the `object` (`found`: true, false when not among the objects read, or null when the file was not read cleanly, with `not_known_because`), each decoded reference to it from another object in `uses` (holder, place, target, `via`, `resolution`, and for a script its `script_role`), `total`, `truncated`, `nothing_known_unread` and `coverage`. A name not found is the error `not_found` or `not_known`. Reads metadata only. [Design analysis](#design-analysis) |
| `broken_references` | optional `limit` | each decoded reference whose target was not found among the objects read, in `references`, with what was not found in `missing` (resolution `target_not_found`; only for a file read cleanly), `total`, `truncated`, their `meaning` and `coverage`. [Design analysis](#design-analysis) |
| `unused_objects` | optional `kinds` (`table`, `field`, `occurrence`, `layout`, `script`, `value_list`, `custom_function`, `data_source`; all when absent) and `limit` | the `objects` for which no reference from another object was found in what was read, each with the finding `no_reference_found`: candidates to check, not objects known to be unused; `nothing_known_unread` per kind, their `meaning`, `total`, `truncated` and `coverage`. [Design analysis](#design-analysis) |
| `get_source` | optional `include` (`scripts`, `field_formulas`, `custom_functions`, `layouts`, `value_lists`, `custom_menus`; all when absent), `limit` (objects; default 500, at most 100,000), `max_bytes` (default 100,000, 1,000 to 50,000,000) and `cursor` (the page before's `next_cursor`) | one page of `items`, scripts first, then fields, then custom functions, then layouts, then value lists, then custom menus, each kind by id: a script's `get_script` summary (`ref`, `revision`, `folder`, ...), its `source` and its counts of steps with stored options and stored whole; a field's `ref`, `name`, `table` and `formulas` (each `part`: `calculation`, `auto_enter`, `validation`, `validation_message`, `storage_path`, `display_names`; its `context` occurrence and `text`, or text null and why it is `unreadable`); a custom function's `ref`, `name`, `parameters` (null with `parameters_unreadable` when they do not read) and `body`; a layout's `ref`, `name` and `formulas`, then each of its objects with source: its `ref` (as `get_layout` gives it), `key`, `name`, `object_kind`, `layout` and `formulas` (each `part` as in [Bulk source](#bulk-source), with an `index` where there are several), then its table view's objects likewise (`table_view_object`); a value list's or custom menu's `ref`, `id`, `name` and `formulas`. `listed`, `total`, `totals` per kind, `truncated`, `stopped_by` (`limit`, `max_bytes`), `next_cursor`, `bytes` (the `result`'s own size), and `cut` for an object whose texts were cut to fit. Reads metadata only. [Bulk source](#bulk-source) |
| `search_source` | `text` (1 to 1,000 characters, one line), optional `case_sensitive` (default false), `include`, `limit` (matches), `max_bytes` and `cursor` as `get_source` | each match in `matches`: the object's `ref`, `kind`, `name` (a field's `table`, a layout object's or table view object's `layout`), the `part` (`source`, a formula's part, `body`, a layout's, layout object's or custom menu's part with its `index`), `line` and `column` (characters, from 1), a script's `step` and the `line_text` (with `line_text_column` when only part of the line); `total` matches, `objects_matched`, `objects_searched`, the texts `not_searched` and why, `truncated`, `stopped_by`, `next_cursor`, `bytes`. A cursor into a text that changed since is the error `conflict`. Reads metadata only. [Bulk source](#bulk-source) |
| `script_calls` | `script` or `script_name`, optional `direction` (`calls`, `callers`, `both`, the default) and `limit` | the `script`, and in `calls` and `callers` the `scripts` reached through performs with their `depth`, the `performs` among them with each step and `script_role`, the `other_references` between the scripts walked and other scripts that are not performs, and the `cycles`; `nothing_known_unread` and `coverage`. A name not found is the error `not_found` or `not_known`. [Design analysis](#design-analysis) |

**References** are `kind:id@file` with the file's own ids:
`script:5@Tasks.fmp12`, `table:32769@Tasks.fmp12`,
`field:32769.2@Tasks.fmp12`, `occurrence:13631489@Tasks.fmp12`,
`layout:1@Tasks.fmp12`, `value_list:3@Tasks.fmp12`, a layout's
objects `layout_object:1.4@Tasks.fmp12` (layout 1, object key 4), and
for the analysis commands `custom_function:1@Tasks.fmp12`,
`data_source:1@Tasks.fmp12` (as `inspect` gives it) and
`relationship:1@Tasks.fmp12`. A
reference naming
another file than the one connected to is refused (`wrong_file`); it is
never resolved to an object of this file with the same id. A name
(`script_name`) must name exactly one script: exact match first, then
ignoring case, as FileMaker matches names; a shared name is
`ambiguous_reference` with the candidates' references; `table_name` names
a table the same way, `layout_name` a layout and `field_name` a field of
the layout's table. Occurrences of another file's tables have no `table`
and name their `data_source`.

**Related-file warnings.** With `occurrences` or `data_sources` (and so by
default), `inspect` gives `related_file_warnings` when the file's own data
source definitions leave tables unavailable: a data source one of its
occurrences uses that is not among the file's data sources, has no paths,
or has paths OpenMaker cannot read, or whose paths name no file OpenMaker
opens (it opens a plain file name on the file's host, or an `fmnet` path
to a host and port, not folders, volumes or other forms). There is no
field when there are none. The same file gives the same warnings on a new
connection and on a reused one, whatever earlier commands read: when
another client has changed the file's occurrences or data sources since
the reused connection read them, the warnings come from a new one. `inspect`
opens no related file, so it does not say whether the file a data source
names is hosted, reachable, or admits the account: only opening the file
tells that, and a related file opens when a command first reads one of its
occurrences. No command reports whether that open succeeded.

**Revisions** come in two kinds, both defined once in
`om_hbam::design_paths` ([server-storage.md](server-storage.md) sections 4
and 9). An **edit token**, `sha256:` and 64 hex digits, guards an edit:
`revision`, `expected_revision` and the other `*_revision` parameters and
results of the commands above are edit tokens, but for `compare_designs`,
whose `*_revision` results are design revisions. A **design revision**,
`design-sha256:` and 64 hex digits, is what `compare_designs` reports: the
hash of an object's Design pieces alone. It leaves out step data, the
places the specs name for a stored password or key, and every piece no
rule identifies; it does not prove that no other key of a design catalog
holds one (server-storage.md section 4, "What the rules cannot see"). A
design revision is refused where an edit token is expected, and it is
comparable only with one of the same version (`design_revision_version`,
now 1). An object holding step data, or a piece no rule identifies, has
none ([Comparing designs](#comparing-designs)).

Edit tokens are computed over an object's stored content in a canonical
form, used by `om-author`, the host and the desktop client alike. A script's
`revision` covers its whole member `[17, 5, S]`; a layout's its whole
member `[4, 5, L]` (definition, parts, objects, object attributes and the
layout's indexes); a value list's its member `[21, 5, V]`. Each leaves
out only modification stamps (`fc`, `fc 01` to `fc 03`), so a save that
stores the same content keeps it, and any other change changes it,
stored passwords included: an edit that changes only Re-Login's password
is applied, and a request made from a token older than another client's
password change is a `conflict`. The token is exchanged only between a
client that has read the member and the host, so it shows neither side
anything it does not hold. A script's token leaves out the member's own
stamp only and counts whether each key is stored as a list; every other
leaves out every stamp in it and does not count list flags. A table's
`fields_revision` (`inspect`) is the second form over its whole field
catalog `[T, 3]`: any field added, renamed, changed or deleted, by anyone,
changes it, and so does a serial number taken by a new record
([#717](https://github.com/OpenMaker-Dev/openmaker/issues/717)). Each
table's listed fields and revision come from the same downloaded
catalog. A concurrent edit leaves that observation stale together, so its
token detects the change. This is not a transaction covering all
metadata in the inspection. The file's `layouts_revision` is the second
form over the layout catalog's index `[4, 1]`.

A value is hashed as the bytes it holds, the same whether the file keeps
it whole or split, so a file written and read back keeps every token. A
node is a split value by the format's rule (file-format.md 3.6): no value
of its own, a first child `00` with a header of 4, 8 or 12 bytes whose
first `u32` is the total length, then children keyed 1 to n as serial
keys in order, each a leaf, every one but the last 1,000 bytes and the
last 1 to 1,000, adding up to the total, and nothing else. A list that
meets the rule is a split value as far as the format can tell, and is
hashed as one. Before this, a split value was hashed as its header and
pieces, so tokens of content holding one have new strings: in FileMaker
Pro 26's 66 starter files 75 of 330 scripts, 245 of 418 layouts, 72 of
264 value lists and 94 of 341 `fields_revision`, `layouts_revision` and
script catalog index tokens; every other token is the string it was. The
host accepts a token in either form for the current content and answers
in the form the request named, so an older client reads back the token it
computes and goes on working. A newer client against an older host cannot
be helped: for such content every edit is a `conflict`, reading the
object again gives the same token and the next edit the same answer,
until the host is updated. An older client against a newer host can also
report `verification_failed` after a save that was made: when the edit
itself makes a value split (Set Value List Values with text such as
`タスク` that is stored in pieces, in a list held whole before), or when
it repeats an edit that already succeeded with the token from before it
(an exact retry), the host cannot tell which form the client speaks, as
both forms agreed or the token is the earlier content's, and answers in
the new one. The client then reads the object back, computes the older
form and reports the mismatch. The save was made: reading the object
again shows it, with a token the client accepts. `om-author`, the desktop
client and OpenMaker Server are released together, so this needs a mixed
installation.

**Errors** (`error.kind`): `invalid_request`, `connection`, `not_found`
(for any command, the file itself: the host refused the Open because it
has no open file of that name, one it does not host or has closed, so no
Login was sent; `details.status` is the Open's status, 20405, `0x4fb5`
`kFileNotFound` in
[network-protocol.md 5.5](re/network-protocol.md#55-open-op-78-and-record-transactions).
For the design analysis: not among the objects read, in a file read
cleanly, a finding with its `details.coverage`), `not_known` (the design
analysis read the file but not cleanly, so whether the object is there is
not known; `details.reason` says what made the read not clean and
`details.coverage` gives the rest),
`wrong_file`, `ambiguous_reference`, `unsupported`, `permission_denied`,
`conflict`, `locked`, `invalid_source`, `invalid_name`, `duplicate_name`,
`outcome_unknown`, `save_failed`, `verification_failed`. An
`outcome_unknown` result means the save could not be confirmed: the answer
was lost, or OpenMaker Server answered status 65535, as it does when its
save renamed the new copy over the file and could not flush the folder
(the change may or may not be in the file, which takes no more changes
until it is hosted again; docs/server-storage.md 5). `save_failed`
(800, 809, 810) means nothing was written. For an
OpenMaker Server script save, read the script again and compare its
revision with `after_revision` and `previous_revision`. The same edit from
the same revision reports `already_applied` if the script has the requested
steps. The same `create_field` request reports `already_applied` if its field
is present. For FileMaker Server script saves, see
[How writes reach the file](#how-writes-reach-the-file).

### Reading security

`get_security`, and File > Manage > Security on the desktop, read the
file's security catalog `[23]` through OpenMaker Server's Describe
Security (operation 5, below). The host decodes it and sends only these
facts:
- for each account (`[23, 1, 5, A]`), its name (key 16), kind `02`, status
  `0a` (active, and "must change password") and privilege set `0b`;
- for each privilege set (`[23, 2, 5, P]`), its name (key 16), record flags
  `02` and password lifetime `0c`;
- for each extended privilege (`[23, 3, 5, E]`), its keyword (key 16) and
  the sets that have it (`05`).

It never reads an account's password verifier `06` or its undecoded `04`,
so neither can reach a client, a result or a log. What the host cannot read
is `null`, never a default. Record access is named only for the observed
first flag bytes: `55` create, edit and delete; `54` create and edit; `10`
view only (docs/re/session-identity.md 2). Other values give the flags in
hex with no reading.

Only an account of the file itself, in the file's verified built-in [Full
Access] set (docs/re/local-files.md 2.3), may read it. Any other account is
`permission_denied` (status 9), and a session without the file open is
status 100. Another host, FileMaker Server included, is sent nothing:
`unsupported`. Accounts and privilege sets cannot be created, changed or
deleted here. How FileMaker writes an account is specified
(docs/re/local-files.md 2.4; whether FileMaker accepts OpenMaker's writes
is [#12](https://github.com/OpenMaker-Dev/openmaker/issues/12)), but a
set's checksum is not (#474). The rest of a set's members are specified
(docs/re/session-identity.md 2) but Describe Security does not read them
yet: set descriptions, per-table record and field access, layout, script
and value list access, the other privileges and menu commands.
`capabilities` lists `security` as unavailable for that reason.

### One description per command

Each command is described once, in `om_author::catalog`, and every way in
reads that description: the request parser, the CLI, the MCP tool list
(each tool's title, description and input schema), `capabilities` and the
service's checks before a write. Each command's `effect` says what it can
change: `reads` nothing, `authors` the file's design, `runs` a script, or
`edits` a record's field as a user's choice in a window does.
A command that authors needs the host's grant (`script_steps`, `fields`,
`layouts`, `new_layouts`, `layout_objects`, `object_deletion`, `texts`, `layout_copies` or `layout_deletion`). OpenMaker Server's authoring extension
reports these grants for the current account. For FileMaker Server 26,
`capabilities` offers `apply_script_steps` when the authenticated account's
privilege set is verified as [Full Access]. It reports other design edits
as unavailable there. MCP tools are
marked read-only only for `reads`; `run_script`'s tool is marked
destructive, not idempotent and open-world, so a client does not retry it
on its own. `commands` returns the descriptions with each command's
parameters as JSON Schema, without a connection, so a program using the
CLI or `request` can learn the commands the way an MCP client learns them
from the tool list. Results are not described there yet; this page
describes them.

### Script source

The text is the Script Workspace's copy form: one step per line, a tab per
block level, `// ` before a disabled step, `# ` before a comment. A step
whose visible text leaves something out carries it in `Stored …` options
(`fidelity: "extras"`), or whole as `Stored step` (`"raw"`), so the text
reads back to the same steps. Leave those options as they are when the
step is not being changed.

Compiling lines the edited text up with the script's own step texts. A
line that is unchanged keeps its step exactly as stored (data key, data,
item UUIDs); any other line is read as a new step with the file's names
and locale, through the parsers the Script Workspace uses
(`om_scripts::display`, `om-formula`). Text that is this file's own may
carry its `Stored …` ids; other text may only name objects, so a step
copied from another file never binds to whatever has the same ids here.
Steps must nest (If/End If, Loop/End Loop, transactions). Problems come
back as `diagnostics` with the line each is on. Step XML is not read in
this version. Limits: 8 MiB of text and 20,000 steps, as for a paste.

A step that performs a script of another file shows the data source by
this file's name for it and the script by that file's name for it:
`Perform Script [ Specified: From list ; “Send” from file: “Invoices” ;
… ]`. The step stores the other file's script id. To name it, the
commands that show or read step text open the file the data source
names, as they open a related file whose table a step reads (the same
paths and account), whether or not an occurrence uses the data source,
and read that file's script catalog index. Each file's index is read
once per command, however many data sources name the file. A name
longer than 1 KiB, or one that does not read, is not used: that script
shows as `<unknown>`. A file whose names pass 4 MiB, or past 16 MiB of
names in one command, names none of its scripts.

A line typed as `“Script” from file: “Data source”` is read with the
ids those names give, so a step can be pointed at another file's
script, or its parameter changed, by name
([#1937](https://github.com/OpenMaker-Dev/openmaker/issues/1937)). Only
Perform Script and Perform Script on Server (with Callback) take
another file's script; Install OnTimer Script, which schedules a script
of the current file, refuses one. The name must be one script's: the
index lists a separator as a script, so the script the name selects is
read from that file to check it is one. Showing step text checks each
named script the same way, since the text is read back to confirm it,
so a command reads one script definition from that file for each
distinct script of it that it shows. The edited line's `Stored` options
cannot make the step perform another script than the one it names
(another id, this file's script, or none): such a line is refused. A
name that file does not give is refused too, even with a whole `Stored
step`.

When that file cannot be opened (the host does not have it, refuses the
account, or cannot be reached), the script shows as `<unknown>`, and the
line's `Stored key 20` and `Stored reference` keep the step's data
source and script id. An edited line keeps that id only when the line
names the data source its `Stored key 20` holds: the id is that file's,
which no name of this file gives, so it is taken as the step's own. A
line naming another data source, a line without the stored data source,
and one naming no data source of this file are refused. What FileMaker
shows for such a step is not measured.

When you edit or paste a Perform Script on Server with Callback line,
a callback chosen from the list must have a unique name in the specified
file, or in the open file if the line names no data source. That name
determines the script even when a `Stored slot 3` option holds another
script id. An unknown callback, a conflicting stored data source or a
stored change of callback mode stops the edit
([#2116](https://github.com/OpenMaker-Dev/openmaker/issues/2116)).

### New fields

`create_field` adds a **normal field with stored values** of a scalar
type, with FileMaker's defaults: no auto-enter or validation, indexed as
needed ("Automatically create indexes as needed"), one repetition, the
index language most of the table's fields have (English in a table without
fields), and the optional comment. The name must be one a calculation can
name without `${…}`: at most 100 characters, no operators or other
delimiters, no leading digit, period or `$`, no space at either end, no
`and`/`or`/`xor`/`not` word, not a function's name, no control characters
(`invalid_name`), and one whose name list key OpenMaker can build
(re/schema-path.md 5.6; the names it cannot are in schema-manager.md,
"What it refuses"). It must not have the primary weights of another of the
table's fields, so neither case nor accents tell them apart, nor what
FileMaker's catalog language equates (`ı` and `i`)
(`duplicate_name`, naming the field that has it): FileMaker's keys tell
accents apart, and whether FileMaker Pro takes `Grosse` beside `Größe` is
not established.

The host does what Manage Database's save of one new field stores
(re/schema-path.md 2.3, 5.1, 5.5, 5.6, 8.1), in the table's field catalog
`[T, 3]` only:

- the member `[T, 3, 5, F]`: the 26-byte definition `02`, the comment
  `03` if any, the name `10`, two fresh UUIDs `d8`, `d9`, and `fc 01` to
  `fc 03` (a new member has no `fc`);
- its id `F`: the serial key after the larger of the index's last issued
  id `[T, 3, 1, 00]` and every member's (file-metadata.md 1; references
  give it as the key read big-endian, as for every field);
- in the index `[T, 3, 1]`: the last issued id, the name in the name list
  `01` and in the name list by type `06` (when the index has one), the
  next display position `03`, the member count `04` plus one, and the
  index's stamp with `fc` counted up.

Every other key of the catalog, known or not, is kept byte for byte;
`create_field` checks the other fields again on the read-back. A catalog
without an index, or whose index lacks its name list, display order or
count while it has fields, is refused (`unsupported`): every file FileMaker
made has them, and OpenMaker does not rebuild them. A new field holds no
values, so no record work is listed for op73 (re/schema-path.md 7.2), and
calculations, layouts and scripts are not changed.

`plan_field` runs the same planning code
(`om_data::field_catalog`) against the catalog as it is: the id it shows is
the one the host gives unless the table's fields change first. The host
plans again under its locks and answers with the id it gave.

### What an apply changes

Only the script's step list `04` and step data `05`, plus the
modification stamp the host writes. The script's id, name, folder,
"Include in menu", "Run script with full access privileges", every other
stored key (known or not) and step data no step uses are kept byte for
byte; `apply` checks them again on the read-back. New steps get fresh
step data keys above every key the script held.

### Fields on layouts

`place_field` puts an **edit box** showing a field on an existing layout,
on top of its objects, with an optional **text label**: what FileMaker
Pro's Layout mode stores when a field is dropped on a layout's body
(re/layout-model.md 5, 10.5). The field must be one of the table the
layout shows records of (not a related field) and not a container; the
layout must be a layout (not a folder or separator) with a definition,
not responsive, with a body part, and objects OpenMaker reads. Both frames
must lie inside the body part and the layout's width (Browse shows nothing
beyond it), not overlap each other, and not overlap a container — a group,
portal, tab or slide control, popover or button bar — whose contents
FileMaker Pro would make them. They may overlap simple objects (fields,
text, shapes), which stay beneath; the plan lists them (`overlaps`).

The host plans with `om_data::layout_placement`, as the client does, and
writes into the layout member `[4, 5, L]` only:

- the object store `07`: the new objects' `LayoutObject` encodings and
  root keys appended to the stored encoding, so every stored byte, unknown
  fields included, is kept and the new objects are on top of the root
  stack. The field object is type 1 with the edit box style type (61),
  the field's first repetition, one repetition shown, anchored left and
  top, and the other settings the templates' edit boxes have; the label
  is type 2 with the text box style type (70). Neither has a local style
  but the rotation FileMaker Pro writes, so the layout's theme styles
  them;
- an attribute record `[4, 5, L, 05, O]` for each object: an empty name
  `10`, fresh UUIDs `d8` and `d9`, for the edit box its tab order
  position `07` (and, where the layout stores a Table View layout, the
  columns' data format record `0d`, below), and for the label its text
  `01` (a plain SCSU value, as the templates store a plain label) and a
  text height of 0 `0d`;
- the field reference index entry `[4, 5, L, 01, <occurrence>, <field>,
  <object>]` (an empty value, as every field object in the templates has);
- both objects at the end of the body part's list of its objects `[4, 5,
  L, 03, <body>, 07]`, its count raised and every stored entry kept. Every
  top-level object FileMaker saved is in its part's list, and FileMaker
  Pro's Browse did not show an edit box missing from it (issue #166,
  re/layout-model.md 10.5);
- the edit box's entry in the layout's object index `[4, 5, L, 0a, <top,
  left, n>]`: its frame's top and left, the number of objects before it in
  the object tree, and its key. Every field object FileMaker saved has
  one. The index holds whole points, so the field's frame must start at
  whole points (status 3 otherwise);
- the edit box's entry in the layout's tab order `[4, 5, L, 15, <n>]`,
  holding the same reference as its object index entry, at the position
  after the greatest stored one; every stored entry and gap is kept, and
  the label stays outside the order
  ([#316](https://github.com/OpenMaker-Dev/openmaker/issues/316));
- the last object key issued `[4, 5, L, 05, 00]`, raised to the new
  objects' keys;
- where the layout stores a Table View layout `[4, 5, L, 0d]` (every
  layout OpenMaker makes does, #825, #839), the field's column there, as
  FileMaker Pro's Field tool writes it (re/layout-model.md 10.14): the
  empty column taken out, the field's column added with the next key and
  a new empty column after it, with their field references, body list,
  object index and tab order entries, and each with the 213-byte data
  format record Pro gives every column (the field object gets it too);
  the field's column repeats -1, as Pro's. Without the record, Pro empties
  the view when it saves the layout, then quits in Table View (#886).
  FileMaker Pro shows that table, so
  without the column the field is no column of it, and a layout with no
  stored table view shows a placed field as two columns (#815). A table
  view OpenMaker does not add to (an object that is not a top-level
  column, no body, a position between whole points) is kept as stored;
- the layout's stamp (`fc` counted up, `fc 01` to `fc 03`).

Object keys are the next after every key the layout uses (its objects,
root stack, containers' children, attribute records, field reference
index and part lists), every key its object index and tab order entries
name, and the last key it issued. A layout whose object tree does
not reach each of its objects once, whose object index already holds the
new edit box's position in that tree, or whose body part has no list of
its objects that OpenMaker reads, is refused (status 3). Nothing else is
written: no object name, other data formatting, script trigger,
conditional formatting or hide condition, and no other layout index
(re/layout-model.md 10.5).
Every other key of the layout, known or not, every stored object's
attribute record and every index entry are kept;
`place_field` checks them again on the read-back, decodes the layout as
the desktop client does (`om_layout::Layout::decode_from_tree`), and
checks that the client lists the new object among the layout's fields,
that the parts are as they were but for the new objects at the end of
the body's list, and that the object index, the tab order and the edit
box's position in it are the plan's.

A request repeated after a lost answer finds its objects on top of the
stack (the same field at the same frame, and the same label) and reports
`already_applied` without writing; any other placement from an old
revision is a `conflict`.

The desktop's Layout mode places a field the same way: its Field tool and
Save Layout call `DataProvider::place_layout_field`, which the native
provider implements with the same plan and the same `place_field` request,
at the revision of the layout the window showed ([desktop
client](desktop-client.md), "Layout mode and Manage Layouts"). Fields
placed from the window and from `place_field` read back the same way
(`get_layout`).

### Texts on layouts

`place_text` puts a **text object** holding one line of text on a layout's
body on its own, on top of its objects, as FileMaker Pro's Text tool
places one: the same text object, attribute record (its text, a text
height of 0, an empty name and fresh UUIDs) and entry at the end of the
body part's list that `place_field` writes for a field's label, the last
object key issued raised to its key, and the layout's stamp. A text has no
object index entry and shows no field, so nothing else changes
(re/layout-model.md 10.5). Its frame follows `place_field`'s rules: inside
the body part and the layout's width, over no container. A request
repeated after a lost answer finds the same text at the same frame on top
of the stack and reports `already_applied`; any other request at an old
revision is a `conflict`. The desktop's Text tool places a text the same
way at Save Layout (`DataProvider::place_layout_text`, the same request).
What FileMaker Pro's Text tool itself writes is not measured.

`set_text` changes a stored text's words, a field's label's included, as
typing into it in FileMaker Pro's Layout mode does (operation 20, planned
with `om_data::layout_placement::plan_words` and saved as an object edit
is: behind the layout's exclusive lock, its member stamped). Its attribute
record's `01` is written again as a placed text's is, every other key of
the record and the member as stored (re/layout-model.md 10.16). Refused:
an object that is not a text; words that are styled, hold a merge field
or are a calculation; new words that are empty, longer than 1,000
characters, or hold a line break, a merge field's `<<` or another control
character. A request the text already holds reports `already_applied`;
any other at an old revision is a `conflict`.

### Portals on layouts

`place_portal` puts a **portal** on a layout's body, on top of its
objects, as FileMaker Pro's Portal tool, Portal Setup (its defaults but
the number of rows) and Add Fields to Portal make one (operation 21,
planned with `om_data::layout_placement::plan_portal`; re/layout-model.md
10.17): the portal showing `rows` rows of a table occurrence the
relationship graph joins to the layout's own, directly or through others;
the fields named, of that occurrence's table, side by side in its first
row as its contents (4 points in and apart, at most 249 by 31 points
each, narrower and lower where the portal is); the portal's and each
field's references, attribute records with fresh UUIDs, the portal's
object index entry with its fields nested at their Browse positions
(including the theme's portal insets), the fields in the
tab order, the portal at the end of the body's list, a column per field
in the stored table view as for a placed field, the last key issued, and
the layout's stamp. FileMaker Pro's saved positions for portal styles
0 and 2 are unmeasured ([layout model, 5.4](re/layout-model.md#54-field-control-styles-fieldlayoutobjectdisplaytype)).
The frame follows `place_field`'s rules. Refused: the
layout's own occurrence or one not related to it, no field or more than
20, a container field, rows that leave no room for a field. A request
repeated after a lost answer finds the same portal on top and reports
`already_applied`; any other at an old revision is a `conflict`. Portal
Setup's other options (sorting, filtering, deletion, scroll bar,
alternate rows) stay at Pro's defaults, and the desktop has no Portal
tool yet.

### Web viewers on layouts

`place_web_viewer` puts a **web viewer** on a layout's body, on top of its
objects, as FileMaker Pro's Web Viewer tool and Web Viewer Setup make one
with a custom web address (operation 28, planned with
`om_data::layout_placement::plan_web_viewer`; re/layout-model.md 10.19).
- **The address** is calculation text, compiled against the file's names
  (`om_data::layout_placement::compile_address`). Unqualified field names
  are fields of the layout's table occurrence, and a field name stands
  for that occurrence's field. A calculation that does not compile is
  refused with FileMaker's message for its error.
- **The options** are Web Viewer Setup's six check boxes, by name:
  `allow_interaction`, `display_in_find_mode`, `display_progress_bar`,
  `display_status_messages`, `encode_url` and `allow_javascript_scripts`.
  Unnamed ones keep Pro's defaults for a new viewer (interaction, progress
  bar, status messages and encoding on). Only the combinations Pro was
  seen to store are written:
  - the defaults (`0x800d`);
  - the defaults with one option changed: JavaScript scripts on
    (`0x80cd`), Find mode on (`0x800f`), encoding off (`0x802d`) or
    interaction off (`0x800c`);
  - interaction, Find mode and JavaScript scripts on with the rest off
    (`0x80e3`), and that with the progress bar on (`0x80e7`).

  Any other is refused before anything is sent, as what Pro stores for it
  is not measured
  ([#896](https://github.com/OpenMaker-Dev/openmaker/issues/896)).
- **What is written** are the records Pro wrote for its viewers: the
  viewer object, its attribute record (the address under `00 00`, the
  data format `00 0a`, one UUID `d8`), its entries at the end of the
  body's list, in the object index and in the tab order, a field
  reference of value `0d` for each field the address reads, the last key
  issued, and the layout's stamp. Every stored object and key is kept.
  The host checks that each field the address reads is a field of one of
  the file's tables, and that the address's text, printed with the file's
  names as Web Viewer Setup shows it and compiled again with them, gives
  back exactly the stored tokens and calculation, so what Setup shows and
  what Browse evaluates cannot differ. An address that does not read back
  is refused; so are fields whose occurrence name ends, or whose field
  name begins, with a colon, which would show as `Occurrence:::Field`, and
  fields whose occurrence or field name another one of the file shares
  (older files can hold two fields named alike), whose text could stand
  for either. Some valid addresses are refused too, where OpenMaker's
  printer does not give the same tokens back: names written as `${...}`.
  The address has no context of its own
  (`01 00`, as Pro stores it), so each field is stored with its occurrence
  (`Occurrence::Field`, as Pro stored W1's): `place_web_viewer` qualifies
  the fields it compiles, and the host refuses a field stored without its
  occurrence. An address calling a custom or plug-in function is refused,
  as the host cannot check it against the file's names.
- **Frame and retries.** Its frame follows `place_field`'s rules. A
  request repeated after a lost answer finds the same viewer on top and
  reports `already_applied`. Any other request at an old revision is a
  `conflict`.

Limits: templates (Google Maps and the others) are not offered, and a
viewer's setup cannot be changed once it is placed. The desktop's Web
Viewer tool places viewers with this operation. That FileMaker Pro opens a file with a viewer placed
this way is not yet checked.

### Moving objects

`set_object_frames` moves and resizes objects of a layout: each to its
new frame, all in one edit. It changes only what holds an object's position
(re/layout-model.md 10.7), planned with `om_data::layout_objects` as the
client plans it and written by the host under an exclusive lock on the
layout, in one journaled commit:

- the object's `bounds` in the object store `07`, rewritten where they are
  stored (`om_layout::encode::with_object_bounds`): the four edges change,
  and every other byte of the store, other objects and unknown fields
  included, stays as stored;
- the object's entry in the object index `0a`, keyed again at its new top
  and left, its place in the object tree and its value kept (an object the
  index does not list, such as a text, has none);
- the layout's stamp.

An object must be at the top level and hold no other objects (a field
showing one repetition, a text, a shape, a line, a button or a picture; not
a group, portal, tab or slide control, popover or button bar, or anything
inside one). Its new frame starts at whole points, stays inside the part
that lists it and the layout's width, has a size (a line keeps its empty
side), and does not overlap a container, which FileMaker Pro would make it
part of. A request repeated after a lost answer finds every object at its
frame and reports `already_applied`; any other request at an old revision
is a `conflict`. `set_object_frames` reads the layout back over a new
connection: at the revision the host reported, each object at its frame.

`set_object_frames` and `move_objects` refuse objects locked in Layout
mode with `unsupported`.

The desktop's Layout mode moves and resizes objects the same way
(`DataProvider::set_layout_object_frames`, the same request) at Save
Layout ([desktop client](desktop-client.md), "Layout mode and Manage
Layouts").

`move_objects` takes horizontal and vertical offsets in points, positive
to the right and down. The CLI takes `--dx`, `--dy` and one `--object`
per object. The command uses the same translation as a canvas drag or
arrow-key move: it rounds the offset to whole points, clamps it for the
whole selection at the left and top edges, snaps origins and preserves
object sizes. A zero effective offset leaves the layout unchanged.
The same frame-writer restrictions apply to the entire selection.
A relative move applies only at `expected_revision`. If the revision
changed or a reply was lost, read the layout again to see where the
objects are before requesting another move.

### Arranging objects

`arrange_objects` is Layout mode's Arrange > Align, Distribute and Resize
To:
- It reads the objects' stored frames.
- It gives them new frames with `om_data::layout_arrange`, as the
  desktop's Arrange menu does (re/client-ui.md, "Layout mode: Align,
  Distribute and Resize To").
- It writes them with `set_object_frames`, so the objects it accepts, the
  refusals, the `conflict` at an old revision, `already_applied` and the
  read-back are the same.

Every object named must be one `set_object_frames` can move, the ones that
stay where they are included, so an object that cannot be moved never
anchors the others. A frame with no size, a negative size or a non-finite
edge is refused, whether read or computed. Distribute keeps both endpoint
frames exactly and refuses results whose rounded leading edges would
change the order of the objects. These refusals and a malformed
`expected_revision` report `invalid_request`.

An arrangement that changes no frame (the objects are arranged so already)
writes nothing. It reports `unchanged` at the expected revision, and
`already_applied` at another one, as after a request whose answer was lost.
An arrangement it does not know, or too few objects, is an
`invalid_request`. On the command line, repeat
`--object` for each object and name the arrangement with
`--arrangement`.

### Deleting objects

`delete_objects` deletes objects of a layout, all in one edit. Each object
goes with every record the layout member holds for it
(re/layout-model.md 10.8), planned with `om_data::layout_objects` as the
client plans it and written by the host under an exclusive lock on the
layout, in one journaled commit:

- its definition and its root key in the object store `07`
  (`om_layout::encode::without_objects`); every other byte of the store,
  other objects and unknown fields included, stays as stored;
- its attribute record `05, <object>` (name, UUIDs, text, data formatting,
  tab position, script triggers and calculations);
- its entries in the field reference index `01`, with a field's node left
  without objects, and an occurrence's left without fields unless it is
  the layout's own;
- its entries in the named objects `08` and the tab order `15` (the other
  entries keep their numbers);
- its entry in its part's list `03, <part>, 07`, the count lowered;
- its entry in the object index `0a`, and every entry after it keyed again
  at its object's new place in the object tree, nested entries included;
- in the stored Table View layout `0d`, the columns of the fields no
  remaining field object shows, taken out with the empty column renewed,
  as FileMaker Pro does; a layout left with no field object and no `0d`
  gets the one a new layout stores, without which FileMaker Pro quits when
  it is shown as a table (#814, re/layout-model.md 10.14);
- the layout's stamp.

The last object key issued (`05, 00`) stays, so a deleted key is never
issued again. The objects are those `set_object_frames` moves (top-level,
without contents) that show no image from the file's library: FileMaker
counts each use of a library item and removes the item with its last use
(re/layout-model.md 10.8), which this version does not write, so a
button with an icon, a picture or an object with a library image in its
own styles is refused (status 3), and so are an object another one
names by key (a field's label, which the field names with `labelKey`,
unless the field is deleted in the same request) and a popover button,
whose popover would stay without one. A layout whose object index does not follow its object
tree, or one of whose parts' lists does not read, is refused (status 3):
every layout FileMaker saved has both. A request repeated after a lost
answer finds none of the objects and reports `already_applied`; any other
request at an old revision is a `conflict`. `delete_objects` reads the
layout back over a new connection: at the revision the host reported,
without the objects.

`delete_objects` refuses objects locked in Layout mode with `unsupported`.

The desktop's Layout mode deletes objects the same way
(`DataProvider::delete_layout_objects`, the same request) at Save Layout.

### New layouts

`create_layout` adds a **Form layout for a computer** with one empty body
part, no objects and a stored Table View layout with an empty column,
showing records of the table occurrence named: what
FileMaker Pro's New Layout/Report makes for a computer with Form chosen
shows only in Form view (Claris, "New Layout/Report"). It takes the theme
and width of the layout named, or of the first layout in the file's order
that has a theme; its body is 600 points high. Layouts may share a name.
The name is listed under the key FileMaker Pro lists it under
(re/schema-path.md 5.6), and one whose key OpenMaker cannot build is
refused as an unusable name.
The part set, the body's height, the width and the theme are OpenMaker's
choices: what FileMaker Pro writes for them is not measured
(re/layout-model.md 10.6).

The host plans the layout with `om_data::layout_catalog`, as the client
does, and writes, in one journaled commit under the schema lock `[08]`
(write) and an exclusive lock on the layout catalog's index `[4, 1]`:

- the member `[4, 5, L]`: the `LayoutDef` and body `PartDef` FileMaker
  writes for a layout given only its occurrence, width and body height
  (`om_layout::encode::new_layout_def`, `new_body_part`), an empty object
  store and empty part, name, object and tab-order lists, the theme key,
  the name, the empty `17` and `21` every layout has, Form-only view flags
  `0x10f3080d`, the request's UUID as `d8` and a fresh `d9`, and the
  member's stamp `fc01`-`fc03` (no `fc`: it is new, re/schema-path.md
  8.1), and the stored Table View layout `0d` FileMaker Pro's Create New
  stores on its blank layout (`layout_catalog::table_view`,
  re/layout-model.md 10.14): without it, FileMaker Pro quits when a layout
  with no field object is shown as a table (#814);
- in the index `[4, 1]`: the last issued id, a name list entry (followed
  by the layout's id when the name is already listed, as FileMaker lists a
  second layout of a name), the next display position, the count, the
  layout's entry `07, L` (occurrence and menu set, name, `30`, kind and
  view flags) and the index's stamp counted up.

The id is the one after the index's last issued id and every member's; the
layout goes last in the display order, outside any folder. The name must
be 1 to 100 characters without line breaks or other control characters.
Each request carries a UUID, which becomes the layout's `d8`: a request
repeated after a lost answer finds the layout with its UUID and reports
`already_applied`, at any revision, and any other request at an old
revision is a `conflict`. `create_layout` derives the UUID from the call
and the revision it names, so repeating the same call is idempotent (two
agents making the same call from the same revision get one layout); the
desktop draws a new UUID for each Finish. `create_layout` reads the layout back over a
new connection: the index at the reported revision, the member decoded as
the desktop decodes it (the occurrence, one body part, no objects) and the
layout listed among the names calculations use.

### Duplicating layouts

`duplicate_layout` copies a layout as FileMaker Pro's Duplicate Layout
does (re/layout-model.md 10.9), planned with
`om_data::layout_catalog::plan_duplicate` and written by the host in one
journaled commit under the catalog's write lock, the index's exclusive
lock and an exclusive lock on each library item it counts:

- the copy's member `[4, 5, C]`: the source's, every key and byte as
  stored (definition, parts, object store, attribute records, indexes,
  theme, view flags, unknown keys), with the source's name followed by " Copy", the
  request's UUID as `d8`, no `d9`, each object's `d8` new (its `d9` kept),
  in the stored table view `0d` too, and the source's stamp with who copied it when (its count kept, as
  FileMaker Pro's copy keeps it);
- in the index `[4, 1]`: the last issued id, the name list entry, the next
  display position (last, outside any folder), the count, the copy's entry
  `07, C` (the source's, with the copy's name), and the index's stamp
  counted up;
- for each library item the copy's objects show (a button's, popover
  button's or graphic's `libraryKey`), its use count `[31, 5, N, 12]`
  raised by the number of objects showing it, and the item's stamp count
  `fc` raised by the same number (its user and time kept), as FileMaker
  Pro's copy raises them.

A folder or separator is refused, and so is a layout whose own styles,
parts' styles or objects' styles show a library image, or whose stored
table view's objects show any library item (status 3): how FileMaker
counts those uses is not known. Every use count and stamp is worked out,
overflow checked, before anything is written. The UUID is the request's
identity, as for `create_layout`: derived from the call and its revision,
so a repeat reports `already_applied`; any other request at an old
revision is a `conflict`. `duplicate_layout` reads the copy back over a
new connection: the index at the reported revision and the copy found by
the request's UUID, with the name it is stored under (a repeat after the
copy was renamed reports the new name). The desktop's Layouts > Duplicate Layout and Manage Layouts'
Duplicate make the same request (`DataProvider::duplicate_layout`).

### Deleting layouts

`delete_layout` deletes a layout as FileMaker Pro's Delete Layout does
(re/layout-model.md 10.10), planned with
`om_data::layout_catalog::plan_delete` and `om_data::library_uses::release`
and written by the host in one journaled commit under the catalog's write
lock, the index's and the layout's exclusive locks and each library
item's:

- the member `[4, 5, L]` removed;
- in the index `[4, 1]`: its name list entry, its display position (the
  later positions move up one), its entry `07, L`, the count lowered and
  the index's stamp counted up; the last issued id stays, so the id is not
  issued again;
- for each library item its objects showed, the use count lowered by the
  number of them and the item's stamp count raised by as many; an item
  left with no use is removed, with its library index entries (`06, N`,
  `07, N`, `08, <key>, N`), the library index's count lowered and its stamp
  counted up.

Scripts, buttons and the file's options that name the layout keep naming
it, as FileMaker Pro's deletion keeps them. A folder or separator, the
file's last layout, a layout whose styles show a library image and one
whose stored table view `0d` shows a library item are refused (status 3).
No client holds the layout's lock while it edits the layout: a Layout mode
draft in another client is not protected from the deletion ([#217](https://github.com/OpenMaker-Dev/openmaker/issues/217)). The request's identity is the layout: ids are not
issued again, so a repeat that names it by its reference after a lost
answer finds it gone at another revision and reports `already_applied`;
another layout's deletion at an old revision is a `conflict`.
`delete_layout` reads the layout list back over a new connection. The
desktop's Layouts > Delete Layout... and Manage Layouts' Delete make the
same request (`DataProvider::delete_layout`) after FileMaker Pro's alert.

The desktop's New Layout/Report adds a layout the same way
(`DataProvider::create_layout`, the same request) and opens it in Layout
mode ([desktop client](desktop-client.md), "Layout mode and Manage
Layouts"). Fields go on a new layout with `place_field` or the Field tool.

### Autosizing anchors

`get_layout` lists each object's stored anchor edges as `anchors`, in
Left, Top, Right, Bottom order. Use its object reference and layout revision
to replace that set. The CLI takes comma-separated edge names:

```sh
om-author set-object-anchors --object 'layout_object:1.4@File.fmp12' \
  --anchors left,top,right --expected-revision "$layout_revision"
```

The MCP tool `openmaker_set_object_anchors` takes an array of the same edge
names. The operation saves one unlocked text or field on a fixed layout,
including a direct child of a group or portal. OpenMaker refuses the edit
if an enclosing object is locked because FileMaker's behavior in that case
is unmeasured. It also refuses an empty set of anchors. Clearing all four
and changing anchors for other object kinds remain unmeasured. The desktop
Inspector still shows a read-only summary.

OpenMaker changes only the object's anchor bits in `[4, 5, L, 07]` and
stamps the layout member through the ordinary hosted object-edit path.
The edit preserves the selection bits, enclosing objects and stored
object order. Repeating an edit already in effect returns
`already_applied` without writing. A stale revision with different
anchors returns a conflict. [FileMaker Pro reference](https://github.com/OpenMaker-Dev/openmaker/issues/888#issuecomment-7231598734)

### Field controls

`set_field_control` shows a field object with another control, as the
Inspector's Control style does in FileMaker Pro (re/layout-model.md 5.4,
10.13), planned with `om_data::layout_objects::plan_control` and saved as
an object edit is: behind the layout's exclusive lock, its member stamped.
The host reads what the file says of the object's field (its type) and of
the value list (that the file has it) under the same store guard it plans
and saves the change under.

What changes, in place in the stored object store (every other byte as
stored):
- the field object's `displayType` and `valueListKey`, a missing one
  inserted in field number order; its flags stay as stored, as FileMaker
  Pro's Inspector keeps them. For the one change measured in Pro (an edit
  box to a pop-up menu) the object is Pro's, byte for byte;
- the style's object type, from 61 to 66 by control (65, Radio Button Set,
  from FMUpgradeTool's write alone: no starter holds one);
- the object's custom style names are dropped. They name styles of the old
  object type, so the object takes the theme's default for its new type
  from the file's own theme.

Refused (status 3 or invalid):
- containers, fields showing several repetitions across or down, and
  controls other than these six (a concealed edit box);
- a calendar on a field that is not a date;
- a list control without a value list, and a value list the file lacks:
  the one named, or for a list control the one the object kept;
- a style whose type or custom style fields are not in the form expected.

A request the object already holds reports `already_applied`; any other at
an old revision is a `conflict`.

Where the file differs from Pro's for the same change: OpenMaker keeps the
objects in their stored order, where Pro writes them in an order of its
own, and does not count the change in the layout index's modification
count ([#241](https://github.com/OpenMaker-Dev/openmaker/issues/241)).

### Parts

`change_parts` adds a part, deletes one or sets one's height, as FileMaker
Pro's Part Setup (Create, Delete) and a dragged part boundary do
(operation 22, planned with `om_data::layout_placement::plan_parts`, saved
as an object edit is; re/layout-model.md 10.18). A new part goes where
FileMaker's order of parts puts it, with its type's styles and no objects.
The parts are keyed again from the top, each moving with its object list,
and the objects of every part that moves move with it, their frames and
object index entries included. Refused: adding a sub-summary (it needs a
break field; set one afterwards with `set_part_options`) or deleting one,
a second part of a kind
a layout has once, deleting a part that holds objects (Pro deletes them
with it, after asking) or the only part, and a height that is not whole
points or leaves an object below the part's end. A request the layout
already shows (the part of that kind and height there, the deleted kind
gone, the part at that height) reports `already_applied`; any other at an
old revision is a `conflict`.

### Part options

`set_part_options` sets what FileMaker Pro's Part Definition sets of an
existing part's page options (re/layout-model.md 4.3, 10.15), planned with
`om_data::layout_placement::plan_part_options` and saved as an object
edit is: behind the layout's exclusive lock, its member stamped. In the
part's `PartDef` `[4, 5, L, 03, P, 02]`, every other byte as stored:
- `flags`, as Pro's checkboxes set them: page break before each
  occurrence `0x1`, after every N occurrences `0x2`, restart page numbers
  `0x4`, allow the part to break across page boundaries `0x40`, discard
  the remainder before a new page `0x100`;
- `pageBreakAfter`: N, 1 to 32,767, with `0x2`;
- a leading sub-summary's `breakFieldKey`, the field it is sorted by: a
  field of the layout's own occurrence. The request names the table the
  field was chosen from, and the host checks, under the store guard it
  saves under, that the occurrence still shows that table and the table
  has the field.

For the one change Pro made of each, the `PartDef` is Pro's byte for byte.
Pro also writes the file's history, the layout index's count, the object
store and some library items' counts again on saving; OpenMaker keeps them
as stored ([#241](https://github.com/OpenMaker-Dev/openmaker/issues/241) for the index count).

Refused, as Part Definition offers it (re/layout-model.md 10.15): an
option the part's type does not offer, a trailing sub-summary's or a
navigation part's options, a break both before each occurrence and after
every N, a discard without breaking across pages (and on any part but a
body), after every N without an N from 1 to 32,767, a sort field on any
part but a leading sub-summary, a field the file lacks, any other bit of
`flags`, and a part the layout lacks. om-author's `page_break_after` turns
a break before each occurrence off, and the other way round, as the dialog
does. A request the part already holds reports `already_applied`; any
other at an old revision is a `conflict`. New, deleted or reordered parts,
part types, heights and the alternate and active row state are not
changed.

### Layout width

`set_layout_width` sets a layout's width, `LayoutDef.baseWidth`
(re/layout-model.md 10.12), as an object edit is saved: planned with
`om_data::layout_placement::plan_width` and written by the host behind
the layout's exclusive lock, its member stamped. Only that double of the
definition changes; every other byte stays as stored. The width is 1 to
32000 points (OpenMaker's bound, as for frames); objects beyond it stay,
off the layout, as FileMaker files keep them. A request the layout already
holds reports `already_applied`; any other at an old revision is a
`conflict`. FileMaker Pro's own width change also raises the layout
index's count and writes the object store again; OpenMaker keeps both as
stored (re/layout-model.md 10.12). The desktop's Layout mode sets it by
dragging the layout's right edge ([desktop client](desktop-client.md),
"Layout width").

### Layout Setup

`layout_setup` sets what FileMaker Pro's Layout Setup sets of a layout's
name, views, General options and "Include in layout menus"
(re/layout-model.md 10.11),
planned with `om_data::layout_catalog::plan_setup` and written by the host
in one journaled commit under the catalog's write lock and the index's
and the layout's exclusive locks:

- the name in the member `[4, 5, L, 10]` and its entry
  `[4, 1, 07, L, 10]`, and in the name list `[4, 1, 01]` its entry under
  the new name's key (with the id after it when another layout has the
  name);
- the views in the view flags `f1` of the member and the entry: `0x2`,
  `0x4`, `0x8` set for Form, List, Table view not available, and `0x200`
  for List or `0x4000` for Table as the default view (neither for Form);
- the General options in the same `f1`, as FileMaker Pro's checkboxes set
  them (`options`, by name): `0x10` set for "Save record changes
  automatically" off, `0x20` for "Show field frames when record is
  active" on, `0x1` for "Delineate fields on current record only" on,
  `0x10000000` for "Show current record indicator in List View" off,
  `0x2000` for "Show alerts when field isn't modifiable or no records
  are present" on (`show_field_alerts`), and `0x8000` for "Enable Quick
  Find" off;
- the Printing tab's "Use fixed page margins" in the same `f1`, `0x40`
  set for on (`fixed_page_margins`; re/layout-model.md 4.2);
- "Include in layout menus" cleared as bit `0x08` of the entry's `f0` and
  of the member's (a member keeps `f0` only when it is not 0);
- the member's and the index's stamps counted up, as FileMaker Pro's
  Layout Setup counts them.

Other bits of `f1` are refused, as are a set of views with none available
or without the default one, folders and separators, and an unusable name.
`f1` and `f0` are read by one rule everywhere, the member's, else the
entry's, each a big-endian integer of 1 to 8 bytes
(`om_layout::stored_layout_word`, `om_data::layout_catalog::layout_word`):
by the host's planner, by `layout_setup` and `get_layout` (both copies
from one download of `[4]`), and by the desktop's dialog
(`Layout::decode_from_tree`). FileMaker keeps both copies, but a layout
whose words are only in its entry keeps them through a rename
([#977](https://github.com/OpenMaker-Dev/openmaker/issues/977)). The edit
token covers the member only, so on such a layout a concurrent change to a
word only the entry holds, which leaves the member as it was (the member
keeps `f0` only when it is not 0), is not seen as a conflict; FileMaker
never stores a layout so.
A request the layout already holds reports `already_applied`; any other at
an old revision is a `conflict`. Pro also writes the layout's object store
again and raises the stamp counts of the library items it shows; OpenMaker
keeps both as stored (re/layout-model.md 10.11).

With `page_margins`, the request is operation 23, operation 16's and the
fixed page margins, planned together
(`om_data::layout_catalog::plan_setup_with_margins`) and written in the
same commit, so a refused setup changes no margins. The margins are
`LayoutDef.customMargins`: the stored `Rect`'s four doubles rewritten in
place (top, left, bottom, right), as FileMaker Pro rewrites them
(re/layout-model.md 4.2), every other byte of the definition kept
(`om_data::layout_placement::plan_margins`). Each margin is 0 to 14,400
points (the largest paper's side; OpenMaker's bound, FileMaker Pro's is
unmeasured); whether they leave room on the paper is checked when the
layout prints. Margins the layout holds already change nothing. FileMaker
Pro also recomputes `printColumnWidth` from the paper and the margins on
its Layout Setup save; OpenMaker keeps it as stored, as the starter
layouts keep 0 beside their margins, and so refuses to change the margins,
or "Use fixed page margins", of a layout printing in columns (`0x400`).
"Use fixed page margins" turned on for a layout that stores no margins it
can read is refused without them, since it would print within the
printer's;
`layout_setup` then sends 36 points each, as the desktop's dialog shows
them and every new layout stores them. `get_layout` reports a layout's
`fixed_page_margins` and `page_margins`.

### Buttons on layouts

`get_layout` gives each button's `action`: each button bar segment's and
grouped button's too, and each popover button's. A button stores one step
(re/layout-model.md 5.3.3). `om_scripts` reads it as the runtime and
design analysis do, and its `text` is the form `get_script` gives:

| `kind` | What it does | Other fields |
|---|---|---|
| `perform_script` | Button Setup's Perform Script | `step_id` 1, `step`, `text`, `fidelity`, `script`, `parameter` (the calculation's text, `null` for none) |
| `single_step` | Single Step: any other step with its options | `step_id`, `step` (its name), `text`, `fidelity` |
| `none` | a button or segment with no step: a click does nothing | |
| `open_popover` | a popover button | `popover`: its popover's reference (`null` when it names none) |
| `unread` | a step whose id or value is not a script step's | `step_id`, `reason` |

`fidelity` and `stored` are a step's in `get_script`: `display` when the
text is the whole step; `extras` when `Stored …` options carry the parts
listed in `stored` (a Perform Script button's usually include `Stored
value: 4`, a value whose meaning is not mapped, script-steps.md 3); `raw` when the step is carried
whole as `Stored step`, for the reasons listed. A Perform Script's
`script` is the script the runtime performs, chosen as it chooses one
(`ScriptStep::script_target`): a name calculation wins over a stored key.
It is one of:

- `by_name`: the text of the calculation that names the script, By
  name's (Specified: By name), or, in a step with no script key, an older
  one in slot 1;
- `ref`, `id` and `name`: a script of this file chosen from the list
  (`name` is `null` when the file has no such script);
- `id` and `data_source` (its `ref` and `name`, as `inspect` lists data
  sources): a script of another file. The id is that file's; this file's
  script with the same id is not it. The `text` names the script as that
  file does, opening the file as `get_script` does (Script source,
  above), and shows `<unknown> from file: “Data source”` when it cannot
  be opened;
- `unread`: why the step names no script that reads: a script choice
  OpenMaker does not know, a file reference that does not read (with the
  `id` when the key reads), By name without a name calculation and no
  key, or, beside the `data_source`, no key for the other file's script.

A button's stored key is read whatever its `kScriptKey` flag says, as the
runtime reads it; the text shows the script only with the flag, as for a
script's step.

One layout's actions carry at most 1 MiB of text and names, counted in
the layout's stored order: each step's `text` and `stored` parts, its
`parameter`, and the `script`'s `by_name` text, script name or data
source name, so a name repeated by many buttons counts each time. A step
whose stored data is more than what is left is not decoded or rendered:
its `script` is read from its descriptor and the few small nodes that
choose the target, without copying its calculations. A rendered step's
name lookups stop at what is left. The first action that does not fit
and every later one keep their `kind`, `step`, and the `script`'s `ref`,
`id` and data source `ref`, give `text`, `parameter` and the names as
`null`, say so in `omitted`, and look up no names.
The file's names are read only when a layout has a button with a step;
without them every reference shows as `<unknown>`.

Placing buttons: the desktop's Layout mode places a **text button** with
a label on the body of an existing layout, with one of two actions (Wire
format below):

- **Perform Script** with a script of the file chosen from the list and
  an optional parameter: operation 7;
- **Single Step**, one other script step with its options, as the Script
  Workspace stores a step: operation 8, which carries the step's
  descriptor (id, value, flags, the 14 `mReserved` bytes) and its data
  subtree.

Both are what FileMaker Pro stores for such buttons (re/layout-model.md
5.3.3); no `om-author` command sends them yet.

The host checks, in this order: the file is not read-only (status 810),
the label (some text, one line, at most 1,000 characters; 5), for
operation 7 that the parameter's Polish stream and, when it has one, its
formatted stream decode (5), and for operation 8 that the step is one a
button may hold (`check_button_step`: a step of the catalog that FileMaker
Pro allows on a button, not Perform Script, enabled, with nothing stored
that its schema does not explain, every calculation's streams decodable,
its data at most 64 KiB; 5, or 3 for options OpenMaker does not edit).
Then the layout exists (105), a script the step names is one of the
file's scripts, not a folder or separator (104 when there is none, 5
otherwise), and the layout's revision. It then plans with
`om_data::layout_placement::plan_button`, as the client does: the same
layouts, frames and overlaps as a field's (Fields on layouts), and writes
into the layout member `[4, 5, L]` only:

- the button's `LayoutObject` (type 10, the `button` style type 80 with
  the rotation only, anchored left and top) appended to the object store
  and the root stack, on top. Its `buttonObj` is the starter solutions'
  plain-label text button: text flags `0x2`, icon size 16, display type 0
  and the step: Perform Script (1), value 4, the script's key in
  `mReserved` (`kScriptKey`), and `kCalculation` with a parameter; or the
  single step's descriptor as sent;
- its attribute record `[4, 5, L, 05, O]`: the label `01` (a plain SCSU
  value), `0d` `00 00`, an empty name `10`, fresh UUIDs `d8` and `d9`, and
  the step's data `11`: Perform Script's only with a parameter, holding it
  as slot 0's calculation (`11, 00 00, 05`, context `01 00`); a single
  step's always, empty when the step has no options;
- the button at the end of the body part's list `[4, 5, L, 03, <body>,
  07]`, its `0a` entry (its frame's top and left in whole points, its
  pre-order index, its key, 0 and 1), `05, 00` raised, and the layout's
  stamp, as for a field.

No tab order entry or `07`, tooltip, name, icon, style or script trigger
is written. A repeated request after a lost answer finds a button with the
same frame, label and step descriptor, and step data the same byte for
byte, and reports it placed with `changed` false; any other placement
from an old revision is a conflict (306), a button that differs only in
its parameter or options included. The client sends operation 7 or 8 only
when Describe lists bit 7 or 8 (`NativeProvider::place_button`,
`place_button_step`), through `DataProvider::place_layout_button`, which
plans it first and refuses locally what the host would refuse.

### Running scripts

`run_script` asks the host to run a script with Perform Script on Server
(script-runtime.md 11), the request FileMaker Pro sends for the step with
"Wait for completion" on, and waits until the script ends. The host runs
it in a session of its own as the configured account, with that account's
privileges: OpenMaker Server runs an account's scripts unless the account
is not in the file's [Full Access] set and the script does not run with
full access privileges. There is no layout, found set or
record; the script finds its own (script-runtime.md 11.5). The
`parameter` is text, which the script reads with Get ( ScriptParameter ).

- **Completed.** The host answered: `last_error` is the script's final
  Get ( LastError ) (0 when it ended without one), or the host's refusal
  before it ran, which uses the same numbers (812 when the host runs too
  many scripts, 104 when it cannot find the script; script-runtime.md
  11.3). On OpenMaker Server a script halted by a server shutdown
  answers 1. The response is `ok` either way; the CLI exits 1 when
  `last_error` is not 0.
- **Refused before sending.** A script that is not found or is a folder,
  a `parameter` over 1,000,000 characters (FileMaker's 513) and a script
  not at `expected_revision` (`conflict`) run nothing. The revision is
  checked just before the request is sent, not atomically with the run.
- **Outcome unknown.** Once the request is sent, a failure (the
  connection lost, an answer that does not read) is `outcome_unknown`:
  the script may have run in part or whole, and whatever it changed stays
  changed. Nothing is retried; check what the script changes before
  running it again.

A waiting run lasts as long as the script does: no client timeout ends
it. OpenMaker Server aborts a script after its `--script-seconds` limit
(default 1800). Not waiting (the step's
"Wait for completion" off) and Perform Script on Server with Callback are
not offered: an agent wants the result.

### Value-list choices

`list_choices` and `choose_value_list_item` are the operations the
desktop's pop-up menus, drop-down lists and option sets use
(`om_data::choice`, issue #178; layout-model.md 5.4).
`choose_value_list_item` chooses in a pop-up menu or a drop-down list;
sets change their values their own way.

**`list_choices`** lists the items the field control `object` offers on
record `record`:
- Each item has its stored `value` and the `label` the control shows: the
  second field's value for a list set to show values only from the second
  field.
- A divider (`-` alone, file-metadata.md 6.1) is marked.
- The items are read as the desktop reads them, through the calculation
  host over this connection, with the account's privileges. This is the
  one command that reads records: the records the list's values come
  from, and for "include only related values" the records related to
  `record`.

The list is complete or the command fails:
- More than 100,000 items is `unsupported`, never the first ones.
- Another file's value list and a calculated list are `unsupported`.
- A table the account cannot read is an error, never a shorter list.

The target must exist and be a field control with a value list on a
layout of this file. `record` must exist in the layout's table.

These are refused rather than guessed: a control inside a portal, a
related field (one of another occurrence than the layout's), and a
control showing several repetitions.

**`choose_value_list_item`** has the parameters and checks of
`list_choices` and an item's `value`. Choosing an item is a user's edit in
a window:
- it enters the field and runs the left field's exit triggers and its own
  OnObjectModify;
- it waits in the record's draft;
- it is validated and committed under the record lock when the record is
  committed, with OnObjectValidate, OnObjectSave and OnRecordCommit able
  to refuse it.

This service has no window: no field focus, no draft and no trigger
engine. So the command answers `unsupported` with `details.unavailable`
= `no_window` (FileMaker's error 3) and changes nothing.
- `capabilities` reports it unavailable for the same reason.
- It never commits a value without the triggers and validation a window
  runs.
- No window-session protocol exists yet for an agent to name a window.

The edit, apply, run loop:

```sh
om-author get-script --script-name Greeting > greeting.json   # source and revision
# edit the source, then plan and apply it with that revision; apply returns the new one
om-author run-script --script-name Greeting --parameter agent --expected-revision sha256:...
```

### Value lists

`set_value_list_values` is what a pop-up menu's Edit… saves on the
desktop (Edit Value List, #869): a list of custom values gets the values
given, in order, written as FileMaker Pro 26.0.3 writes them
(re/file-metadata.md 6.5): the member's values `[21, 5, V, 03]`, and the
host's stamps on the member and on the catalog's index `[21, 1]`; its
definition, name and every other entry stay as stored. Only if the list
is still at `expected_revision`, the revision `get_value_list_values`
reads; then the list is read back over a new connection. A list whose
values come from a field, a value holding a return, or values over 1,000
stored bytes (one piece of a stored value) are refused. Manage Value
Lists' own changes (new lists, sources, options) are not in this version:
`get_value_lists` still reports the catalog read only.

### Calculation name completion

`complete_calculation` answers the query Specify Calculation's
completion list shows while typing (`om_data::formula_editor::completion`,
issue [#69](https://github.com/OpenMaker-Dev/openmaker/issues/69); docs/desktop-client.md), for agents writing formulas:

- The **prefix** is the name the formula scanner reads ending at `cursor`
  (a name runs over the spaces between its words, so `First Na` is tried
  whole before `Na`). `replace` is its range in characters (Unicode scalar
  values), ending at the cursor: writing `insert` there keeps all other
  text, and `selection_after` is the selection in the result (a
  function's first parameter, else after the name).
- **Candidates:** FileMaker's functions and Get functions (the functions
  pane's list, from calc-functions.csv and get-selectors.csv), Get
  selectors after `Get (`, the file's custom functions, the context
  occurrence's fields, and an occurrence's fields after `Occurrence::`.
  Fields are written qualified, as in script steps, with `${...}` where
  a name needs it. Names match from their start, ignoring case; an exact
  name comes first, then names alphabetically, then fields before custom
  functions before functions.
- **References:** fields and occurrences retain their owning file and native
  IDs, including members imported from related files. A root occurrence of a
  related table belongs to the root file; its field belongs to the related
  file. Client-only hydrated IDs are never serialized as references.
- **Refusals:** nothing is completed inside a text literal or a comment,
  inside a word, or where no name ends at the cursor; `refused` is
  `in_text`, `in_comment`, `inside_name` or `no_name`.
- **Sources:** fields and custom functions come only from the file's
  names as the host gives them. Without them `sources` reports
  `no_names`; without a context occurrence, unqualified fields report
  `no_context`. Plug-in functions, occurrence names, variables and
  `Let` names are not offered.

The matching and order are OpenMaker's choices; FileMaker's own list has
not been measured (re/client-ui.md, Unknowns).

### Comparing designs

`compare_designs` compares the designs of two `.fmp12` files on this
computer, a source and a target, and with a `base`, the copy both were
made from, says which side changed what
([server-storage.md](server-storage.md) section 9, "Comparison"). It only
reads the files. Each is read whole and every slot decoded, as
OpenMaker's file reader reads files; only the design catalogs are kept,
with their own indexes (never records, field value indexes, accounts or
the file's status), so it holds each file in memory once, and the tree
of its design catalogs.

Before anything is named, classified or hashed it checks the inventory
of every file (`om_hbam::design_paths::inventory`): the sibling keys on
the way to and within each design catalog in order and unique, as a
file's are; every key under a catalog's member list, of a member with
children or without, of the shape its catalog's spec gives (a font's two
bytes, a base directory's four, a serial key elsewhere); no two objects
of one kind (and table) with one id; no key the decoders, which look
keys up by number, could take for another than the design reading takes:
on the way to a design catalog or at its index and member list (`00 11`
for the scripts' `11`), or in a member (`[00 05]` for a script's step
data, a layout's attribute records or table view, or a button's step
data). A file that fails is refused with
`invalid_request`; `details` give the `file`, the `reason`
(`unsorted_keys`, `key_shape`, `duplicate_id` or `misread`), and where
known the `kind`, the `table` and, when the key has its specified shape,
the `id`, never a key's bytes.

Its objects are every member of a design catalog that has children
(tables, occurrences, relationships, fields, layouts, themes, custom
functions, scripts, privilege sets, extended privileges, fonts, file
library items, data sources, value lists, base directories, custom menu
sets and menus), and for each catalog everything in it that is in no
member object: the catalog's own value, its index with every entry (its
members' entries too), any other branch, the member list's own value,
and the members with no children. Index entries never move between
objects. A member that gains its first child becomes an object and takes
its own node and value from its catalog; one that loses its last child
gives them back. A script's cached name is an entry of its catalog's
index, so renaming a script changes the script and its catalog.

The tree is compared as the file holds it: a value stored in pieces
(re/file-format.md 3.6) is its header and its pieces, never joined.
Files read from disk store each value one way, so equal content compares
equal; a tree held in memory with such a value inline would compare as
different from the file written from it
([#777](https://github.com/OpenMaker-Dev/openmaker/issues/777)). Edit
tokens join the pieces, so they do not differ in this way.

With a base, an object of the source is the target's object of the same
kind and id when the base has it too. An object the base lacks is new
(`presence` `new`); when the other file has a different new object with
the same id, `id_taken` says so: two copies gave one id to unrelated
objects. One the base has and the other file lacks was deleted there
(`deleted_in_other`), with `changed` saying whether this file changed it
since the base. Without a base, two objects of one kind and id are
matched when their names, decoded on both sides, are equal byte for
byte, or when neither has a name (relationships, file library items,
custom menu sets) and all of their content is equal: that is no proof
that they share a history, and a deploy must not rely on it. A field
(and a table's field catalog) is matched only when its table is, by the
same test. Every object matched with none is listed once, in
`only_in_source` or `only_in_target`; among them, one agreeing with
another in id alone is also listed as a possible match (`agrees` `id`),
and so is a field whose id and name agree under a table that is not
matched. Without a base, one agreeing with another in name alone is
listed too (`agrees` `name`, up to 8 per source object;
`possible_matches_left_out` counts the rest). A person settles a
possible match; it is never matched. With a base, a field under a table
the base lacks is new on each side.

Each matched object is compared by its pieces, group by group, whether
it has a design revision or not, and `difference` lists the parts that
differ: `design`; `step_data`, a script's or a button's step data (and,
inferred, a layout table view's), found as the decoders find it (its
keys read by number, server-storage.md section 9), which is compared as
bytes and not read, so a stored password's change and any other change
of a step's parameters are both `step_data`; `unidentified`, a key no spec explains;
`data` and `derived`. An empty list is the same (modification stamps may
differ). With a base, `source_change` and
`target_change` are each side's difference from it, and a side changed
the object when it lists `design`, `step_data` or `unidentified`: a
serial number taken or a checksum over the file's creation stamp is no
change. `changed_by` is `source`, `target`, `both`, or null when neither
side changed it; `conflict` is true when both changed it and the two
still differ in `design`, `step_data` or `unidentified`. The same change
made on both sides, with a serial number taken on one, is `changed_by`
`both`, `difference` `data` and no conflict.

Design revisions are given for matched objects (`source_revision`,
`target_revision`, `base_revision`), for objects in one file
(`revision`) and for possible matches; null where the object has none.
An object has one only when it holds no step data and no piece a rule
does not name. So no script has one, and no layout with a button that
has step data (nor, inferred, one whose table view holds step data,
which no starter file does); in FileMaker Pro 26's starter files every
font and custom menu also holds a key of their own no spec explains
([#765](https://github.com/OpenMaker-Dev/openmaker/issues/765)). Two
copies made separately, such as two language versions of a starter
solution, give each object its own UUID, which is Design: every object
they share differs in Design.

```sh
om-author compare-designs --source Tasks-dev.fmp12 --target Tasks.fmp12 --base Tasks-base.fmp12
```

### Bulk source

`get_source` reads the text of a whole file's scripts, field formulas,
custom functions, layouts' formulas and the formulas of value lists and
custom menus over one connection, and `search_source` finds a text in
them, so an agent can read or search a solution before editing it
without a `get_script` per script (issues
[#1256](https://github.com/OpenMaker-Dev/openmaker/issues/1256),
[#1987](https://github.com/OpenMaker-Dev/openmaker/issues/1987),
[#2207](https://github.com/OpenMaker-Dev/openmaker/issues/2207)). Each
call downloads the script catalog `[17]`, the schema `[3]` with each
table's fields `[T, 3]`, the layout catalog `[4]`, the value list `[21]`
and custom menu `[41]` catalogs, the file's names and the custom
functions `[16]` (once, with the names), as far as `include` asks, and
renders them with what the other commands use: a script's text is
`get_script`'s `source`, byte for byte, with the same `revision`; a
field's calculation, auto-enter and validation formulas are the text
Manage Database shows (`NativeProvider::database_schema_snapshot`), with
the file's functions and locale whenever a field has a formula (not only
a calculation field); a custom function's body and every other stored
formula (a field's storage formulas, a layout's, a value list's, a
menu's) are their formatted stream printed with the file's names
(`om_data::calc_field::formula_text`'s printer; one whose formatted
stream does not decode is shown from its compiled stream, as
`get_script` shows a step's); a button's action is its step as
`get_layout`'s action `text`. A text opens the
related files it names only as needed, as `get_script` does. Neither reads a record or writes anything. FileMaker's nearest features are Save a Copy as XML, the
Database Design Report and the Script Workspace's find, none of which
OpenMaker has; this is OpenMaker's own capability.

**Pages.** Objects are listed scripts first (folders and separators left
out), then fields with at least one formula (by table id, then field id),
then custom functions, then layouts (folders and separators left out),
then value lists, then custom menus, each kind by id. A layout is listed
when its own triggers have parameters, and its objects with source follow
where it is or would be, by key, then its table view's objects with
source, by key. A page ends after `limit` objects
(matches, for a search) or before an object (a match) that would take the
response past `max_bytes`: the command's whole `result`, as compact JSON,
takes at most `max_bytes`, and `bytes` is its size; the response that
wraps it (`version`, `command`, `ok`) is not counted. `related_file_warnings` lists
as many warnings as then fit, and `related_file_warnings_omitted` counts
the rest. `next_cursor` is where a page ended, given back as `cursor` for
the next page, and `stopped_by` says which bound ended it. A page always
lists one object or match when it can. Room is kept for the page's own
fields at their largest; a page's first object or match that does not fit
whole beside them is measured against those fields at their size for a
page of it alone (the warnings counted, none listed; for a search, once
the search has counted every match) and is listed alone. A `get_source`
object's texts are then cut to fit when they must be, `"cut": true`, and
it is named in the result's `cut` with its full and kept bytes (read a
script whole with `get_script`); a search's match shows less of its line
when it must, the match first, then what comes before it, then what
follows, with `line_text_column`. When even the page's own fields, an object's
summary (a name or folder path) or a match's place do not fit, the call
fails with `invalid_request` and the `max_bytes` it `needs`.

**Bounds.** Memory follows the page, not the file: a text is written a
piece at a time and kept only while it fits, so a script's source is never
rendered whole, nor indented past what is kept; its full size is counted.
A search renders one step or formula at a time and folds case a character
at a time, with nothing the size of a line copied. A custom function's
stored name, parameter names and body are read up to 1 KiB, 64 KiB and
1 MiB, and a catalog's up to 64 MiB and 1,048,576 parameter names in all
(`om_data::meta::custom_functions`); its parameters are listed only when
their stored count and names agree, else `parameters` is null with
`parameters_unreadable`. A custom function's body and any other stored
formula, from its formatted stream or its compiled one, are written a
piece at a time too: one longer than 16 MiB as text is not searched, and
is listed in `not_searched`. Each byte of a stored stream can decode into
a token or node many times its size, so formulas are decoded one at a
time, to check that they read and again to print them, never an object's
together; a stored formula whose formatted or compiled stream passes
1 MiB (as a custom function's body is bounded; FileMaker formulas are at
most 30,000 characters) is not decoded, and is listed with text null and
the reason, and in a search's `not_searched`. These bounds are the
source printer's: a layout's objects are first read by the layout decoder,
as `get_layout` reads them, which decodes the compiled streams of their
hide conditions, conditional formats and other object formulas whatever
their size, and keeps them while the layout is read. An object's summary is measured before it is built,
each context occurrence's name measured once, so a summary that does not
fit is never built with its names, and a first object that does not fit
even alone is refused before its texts are rendered. The layout catalog is downloaded
whole, as `get_layout` downloads it, up to 512 MiB: a larger one fails
the read (`connection`), for `get_layout` too. Its layouts are read one
at a time, each layout's objects counted, then their ids read, in the
store that is decoded, before the layout is decoded: a layout of more
than 100,000 objects, or whose objects repeat an id (ids are unique
within a layout, layout-model.md 5.2), is not decoded, so its objects'
formulas are not read, though the layout's own triggers still are. Once
the layouts' formulas and actions kept reach 1,000,000, no more layouts
are read (a layout is read whole or not at all). A layout whose objects
are not read is listed with an `objects` part, its text null and the
reason, and named in a search's `not_searched`. A layout's table view's
objects are bounded as its objects are, and count toward the same
1,000,000; a table view whose objects are not read gives its layout a
`table_view` part that says why. What is kept of a layout is its
formulas' stored streams and its buttons' steps, no larger than the
catalog. The value list and custom menu catalogs are each downloaded
whole up to 64 MiB (OpenMaker's own bound; the custom functions' catalog
is read to the same size): a larger one fails the read (`connection`).
The file's names, which every bulk read builds (and a read of field
formulas builds again), download the value list catalog to the same
bound while a bulk read builds them, so no path of the read holds more.
What is kept of them, and of the fields' storage formulas, is the
formulas' stored streams, no larger than the catalogs. A
step's text, a script's or a button's, and a field's formula are still
built whole: a file whose names repeat many times in one of them expands
as it does for `get_script`
([#2010](https://github.com/OpenMaker-Dev/openmaker/issues/2010)).

**Cursors.** A cursor names the last object by its kind and ids, not by
its place: a page read after the design changed neither repeats nor skips
an object that is still there, and an object added before the cursor is
not listed. A search cursor also names the match's part (`validation`,
...), its byte offset in the part's text and a digest of that text, so a
formula added to the object does not move it. When that text changed
since, the offset means nothing, and the search fails with `conflict`:
search again without a cursor. Each page reads the catalogs again; a
larger `max_bytes` reads them fewer times.

**Formulas.** A field lists each formula it stores and uses: a
calculation field's calculation, and a normal field's auto-entered
calculation, validation calculation and validation message calculation.
Each has its context occurrence. A formula whose text is not stored or
does not decode, and a field whose definition does not read, are listed
with text null and the reason (`unreadable`), never left out. Other files'
fields in a field's formula show as Manage Database shows them. A field
also lists, as stored, its `storage_path` (`[T, 3, 5, F, 27]`, the
external storage path; containers.md 8.1) when its definition stores the
container externally, and its `display_names` (`[T, 3, 5, F, 31]`;
file-metadata.md 1.2) whenever stored, as the design analysis reads
them: FileMaker keeps the display names formula when Customize field
display names is off, and then does not evaluate it, but such a formula
is listed. A storage path kept by a field stored in the file is not; a
field stored externally that keeps no path lists `storage_path` with
text null and the reason, as the design analysis reports it. Lookups
are not listed.

**Layouts.** A layout lists the parameters of its own script triggers;
each of its objects (in portals, button bars, popovers and panels too)
lists, in this order, the formulas its attributes `[4, 5, L, 5, O]` keep
(calc-encoding.md section 8) and its button action: `label` (`2`: a
button's, popover's or tab panel's label; for an object with text of its
own, that text's calculation form), `tooltip` (`3`), `button_text` (`4`,
older layouts), `placeholder` (`6`), `item` (`17/n/5`: a button bar
segment's, panel's or chart item's label), `action` (a button's or
grouped button's step, whose data is the object's `17`, so its items are
not listed apart), `portal_filter` (`37`), `conditional_format`
(`138/n/5`), `hide_condition` (`141`), `active_segment` (`142`),
`calculated_icon` (`145`), `web_address` (`00 00/5`) and `script_trigger`
(`48/5/event/49`). Items and conditional formats have an `index`, their
place from 1 in stored order; a trigger's `index` is its event id, with
the event's name in `event`. An event is keyed by two bytes
(file-metadata.md section 7.1): a trigger keyed otherwise is listed with
no `index`, its text null and the reason, and is not searched, so it
never takes another trigger's place in a cursor. As the runtime and the design analysis read
them, a tooltip is listed only with the object's tooltip flag and a
calculated icon only with its button's flag: FileMaker keeps either
without its flag and never evaluates it, and such a formula is not
listed. Each formula has its `context` occurrence; an action has none. A
layout whose objects do not decode lists an `objects` part with text
null and the reason, as does a layout not read (see Bounds). A layout's
table view (`[4, 5, L, 0d]`, layout-model.md 10.14) is a layout of its
own, with its own object store and attributes; each of its objects with
source is listed after the layout's objects as a `table_view_object`
(`table_view_object:L.K@File.fmp12`, its key the view's own, apart from
the layout's objects' keys), with the same parts read the same way, such
as its script triggers' parameters (file-metadata.md 7.1), and its name
read from the view's attributes as a layout object's is.

**Value lists and custom menus.** A value list lists its `calculation`
(`[21, 5, V, 05]`) only when its definition says the list is calculated
(type 3, file-metadata.md 6.2), as the design analysis reads it: a
formula kept from when a list was calculated is never evaluated, and is
not listed. A calculated list that keeps no formula, and a list whose
definition does not read but that keeps one, are listed with text null
and the reason. A list the account's privilege set gives no access is
left out, as for `get_value_lists`. A custom menu lists its
`install_when` (`[41, 5, M, 25]`) and each item's `item_name` and
`item_install_when` (`[41, 5, M, 05, I, 10]` and `[.., 25]`), where
calc-encoding.md 8.1 places them from FileMaker Pro's code; a saved file
confirmed the item's install-when key, not yet its name's. An item's
`index` is its key read as a number; an item keyed by anything but that
number's shortest form is listed with no `index`, its text null and the
reason, and is not searched, so no two items share a place in a cursor.
FileMaker stores a menu's formulas with no context (`01 00`,
calc-encoding.md 1), so their `context` is null.

**Search.** `text` is matched as a plain substring within each line of
each text, so it holds no line break; lines end at CR, LF or CRLF.
Letters match in either case (each character's Unicode lowercase) unless
`case_sensitive`. Matches do not overlap. In a script, the tabs that
indent a step are not searched; `column` counts them.
`line` and `column` (in characters, from 1) place the match in the text
as `get_source` gives it; for a script `step` is the step index of
`get_script`'s `steps`, which is the steady handle: `get_script` numbers
lines at line feeds only, so a step whose formula holds a CR has more
lines here. `line_text` is the matching line; of a line longer than 400
characters, the 400 from up to 100 before the match, with
`line_text_column`, the column they start at. `total` counts every match,
on every page. Texts that do not read or are too long to search are
counted in `not_searched`, with up to the first 20 named in the room the
page's matches leave.

On a synthetic file of 500 scripts, with 20 ms of round trip, one
`get_source` page holding every script took 1.1 s against 43.2 s for a
`get_script` per script ([measurements](performance/author-script-load.md#bulk-source-1256)).

### Design analysis

`find_uses`, `broken_references`, `unused_objects` and `script_calls`
answer questions across a file's design objects, as third-party tools such
as FMPerception do from FileMaker's Database Design Report (issue
[#691](https://github.com/OpenMaker-Dev/openmaker/issues/691)). Each
downloads the file's design catalogs over a new connection
(`NativeProvider::design_catalogs`): the file's options `[2]`, the schema
`[3]` and each table's fields `[T, 3]`, layouts `[4]`, custom functions
`[16]`, scripts `[17]`, privilege sets `[23, 2]`, data sources `[32]`,
value lists `[33]`, catalog `[64]` and custom menus `[65]`. From them it
builds the file's reference graph (`om_data::design_refs`). It reads no
record and no account, and writes nothing. The graph is built from the
catalogs as a key tree holds them, not from a connection, so a server can
build it from any version of a file it hosts
([server-storage.md](server-storage.md) 9).

**What counts as a reference.** An id one design object stores to name
another, read by the decoder OpenMaker already has for it:

| Holder | References | Read by |
|---|---|---|
| Script step | each stored location of each parameter of the step's schema: a field or a variable's target, a layout, a script (also another file's, through its data source), a table occurrence or base table, a data source, calculations, find request fields, a sort order's fields, summary fields and value lists; an import order's target occurrence and fields and an export order's fields | `om_scripts` (script-steps.md 4, 5), `om_transfer::spec` (11.3, 11.4) |
| Layout | its table occurrence, sub-summary parts' break fields, script triggers and their parameters, and a stored table view's own parts and columns | `om_layout` (layout-model.md 4, 10.14) |
| Layout object | a field object's field and value list; a portal's occurrence and stored sort; a button's or group's step, read as a script step with the data in its attribute `11`; script triggers; merge fields; every formula in its attributes (label, tooltip, older button text, placeholder, portal filter, hide condition, conditional formatting, active segment, web address, calculated icon, item calculations) | `om_layout` (layout-model.md 5.5, calc-encoding.md 8) |
| Field | its calculation, auto-enter, validation, validation message, external storage path and display names calculations; a lookup's occurrences and copied field; the value list it validates by; its furigana field; a summary's summarized and additional fields | `om_data::field_options`, `om_data::meta` (schema-path.md 5.5, 5.13; file-metadata.md 5) |
| Table occurrence | its table, or its data source | `om_hbam::catalog` (file-metadata.md 1.1) |
| Relationship | both occurrences, each match's fields, the sort of a sorted side | `om_data::meta` (file-metadata.md 4) |
| Value list | its fields, the related-values occurrence, another file's data source, a calculated list's formula | `om_data::meta` (file-metadata.md 6) |
| Custom function | its body | `om_formula` |
| Privilege set | the calculations that limit a table's records | session-identity.md 2.1 |
| The file | File Options' startup layout and file script triggers | `om_data::meta` (file-metadata.md 3) |

A formula stores the fields and custom functions it names by id, and its
context occurrence (calc-encoding.md 2.5, 4.2): those are its references.
It stores Design and plug-in functions by id too, but they name no object
of the file. A field is named through a table occurrence and resolves to
the occurrence's table's field; through an occurrence of another file's
table it is `external`. A name in a text literal is never resolved: a
function that looks a name up when the formula runs is listed as a
reference by name instead (below). A reference an object holds to itself
is not a use of it. A formula stored for an option that is off (an
auto-enter calculation of a field that does not auto-enter one, a tooltip
without its flag) is never evaluated and is not read. A privilege set's
access to layouts, scripts, value lists and fields is a setting on those
objects, not a use of them.

**What the results are.** Findings about what was read, to check before
acting on them, never facts about the whole file. A use the analysis
reports was decoded from the file and is a fact. The rest is stated as
what was found:

- `broken_references` lists references whose target was **not found among
  the objects read** (`target_not_found`);
- `unused_objects` lists objects for which **no reference was found in what
  was read** (`no_reference_found`): candidates, not objects known to be
  unused;
- an object asked for that the graph does not have is `found: false` (not
  among the objects read), or `not_found` for a lookup by name; never "does
  not exist".

How far to trust a finding travels beside it, as data: `read_cleanly` and
its `anomalies`, `consistent`, the places not decoded, the references made
by name, and `nothing_known_unread`, per kind. A finding is as reliable as
this code can make it when the read was clean and consistent, nothing
known to be unread could refer to the kind (`nothing_known_unread`), and no
name looked up at run time could name it. Even then, what is listed below
under "What can still make a finding wrong" applies. A stronger guarantee
("certainly unused") is
[#722](https://github.com/OpenMaker-Dev/openmaker/issues/722).

**Read cleanly.** Every result says in `coverage.read_cleanly` whether the
file was read cleanly, and lists its first `anomalies` (`total` counts them
all). The file was read cleanly when:

- the source gave every catalog asked for and reported no failure of its
  own (`unavailable` is empty: a refused download, a download whose later
  reply failed after earlier ones gave part of it, or a base table list or
  key the provider could not read, so that it never asked for those
  tables' fields);
- no stored node was failed: present but not readable in the form asked
  for (a list where a value is expected or the reverse, a value stored in
  pieces that do not assemble, text or a number that does not decode, a
  child asked of a node that is not a list, anywhere on the way to a
  catalog);
- the final walk found no stored node unread and none holding a value
  beside keys;
- no value a reader took was rejected (a formula that does not decode, a
  field binding whose keys do not read, a stored step parameter or key
  list that does not read, several keys without their count or a count
  without its keys, a layout the layout index lists whose member was not
  read as a layout: not given, not readable, emptied, or a folder or
  separator, each said as it is), and nothing unknown was met (an object
  type, a field kind or a step id without a schema, data a step's schema
  does not explain);
- no budget stopped anything (the work and entry budgets, or the
  20,000-step limit of a script).

One anomaly anywhere is enough. When the file was not read cleanly, no
finding depends on which kinds the anomaly could affect: no target is
`target_not_found` (such a reference is `unresolved`), an object the graph
does not have is `found: null` and a lookup `not_known`, and
`nothing_known_unread` is false for every kind. Places OpenMaker knows and
does not decode are not anomalies but coverage, each with the kinds it
could name: a custom menu's items, a chart's or plug-in object's setup,
and the references by name below.

**Consistent.** A client reads the design catalogs in several downloads,
so another user's change between two of them can give a read that is
clean but mixes two versions. The provider reads each catalog index's
modification count `[cat, 1, fc]` before the catalogs and again after,
and `coverage.consistent` is false, with `changed_during_read` naming the
catalogs, when one moved or could not be read. That FileMaker Pro reads
the same count to tell whether its copy of a catalog is current is
specified (schema-path.md 8.2); that any change to a catalog's members
moves it is inferred from that use. It does not catch a change that moves
no index's count, a change to a table's field catalog made after the
schema was read but before that field catalog's count was taken, or a
change to the file's status `[2]`, which has no index. A file read from
disk, or a server reading one version, has nothing to compare and is
`consistent`.

**Results.** Each reference names its `holder` (`ref`, kind, name; a
layout object's layout), the `place` in it (`part`: the step's parameter,
`field`, `hide condition`, `calculation`, `script trigger OnRecordLoad`;
in a script, the `step` with its `index`, the `line` it starts on in
`get_script`'s source, its id and name, and whether it is `enabled`), its
`target`, the occurrence or data source it goes `via`, and its
`resolution`: `resolved`; `target_not_found` with what was not found (a
field, or the occurrence or table it is named through); `external` with
the data source; or `unresolved` with the reason (a catalog that would
hold the target was not read, with the host's reason; the file was not
read cleanly, with what made it not clean; or the occurrence's table is
not known, because its definition is not stored, does not read or does
not decode, or names a data source key that does not read). A reference
to a script also has its `script_role` (below, "Call chains"). A disabled
step's references are listed with `enabled` false. `find_uses` given the
reference of an object not found among those read returns the references
naming it. A lookup by name that finds nothing is an error, `not_found`
or `not_known`, whose `details.coverage` is the same as a result's.

**Coverage.** Every result has `coverage` for the kinds of object it is
about: `read_cleanly` and `anomalies`; `consistent` and
`changed_during_read`; the `read` counts; the `unread` places (anomalies
and the known places not decoded), each with its `reason` (`not_decoded`,
`malformed` or `limit`), `detail` and the kinds it `could_refer_to`; the
references `by_name`; `omitted`, the places past the first 20 of their
kind (the holder's kind and the place, digits folded), each kind of place
with its `count`; the catalogs the host did not give (`unavailable`);
`stopped`, the place where the build stopped at a budget, or null; and
`nothing_known_unread`. The `total` of `unread` and `by_name` counts the
omitted ones; lists stop at `limit`. `read_cleanly`, `anomalies`,
`consistent` and `stopped` are fields of their own, never cut by `limit`.
A detail is at most 300 characters.

**How the catalogs are read.** Readers reach the catalogs only through one
access layer (`design_refs::access`). The tree and the node in each handle
are private fields of that module, so no reader can name or reach them;
the decoders that read a whole node (a script, a value list, a layout) are
called by the layer itself (`At::decode_script` and the others), and what
the reader relies on from them it takes through the accessors. A test
fails if a reader file names the key tree or a node. Every accessor marks
what it gives on the stored node itself: a value taken, a list whose keys
were looked at, or a place declared to name nothing. A value is absent,
read, or present and not readable, and the third is marked failed on the
node when met; nothing turns it into an absent value. At the end one walk
of every catalog the build was given reports, by its path (`stored
4/5/12/119`), each node nothing accounted for, each failed and each holding
a value beside keys, as anomalies. A key with no value is reported too
when nothing took it, since a key's segment can itself name an object. The
walk is charged to the work budget; after a stop it does not run.

A subtree is accounted for whole without being read only for a reason in
one table (`access::Declared`):

| Declared | Places | Source |
|---|---|---|
| catalog index | a catalog's `01`: names, display order, counters derived from its members | schema-path.md 5.1 |
| access settings | a privilege set's object access `09` and a table's field access `05, T, 05`: settings on objects, not uses | session-identity.md 2, 4.1 |
| layout indexes | a layout's `08`, `0a`, `15`, over its own objects | layout-model.md 10.5 |
| file status | `[2]` but the document preferences `18` | file-format.md (catalog 2); file-metadata.md 0, 2 |
| step data | a step's data `[17, 5, S, 5, K]` (or a button's `11`), only when its steps read all of it: every stored place of every parameter read, nothing the schema does not explain, no anomaly | script-steps.md 4, 5 |
| deleted member | a member FileMaker emptied, its key kept | scripts.md |
| reported | a place its reader reported itself | |

Everything else is read through the accessors: stamps, comments, names,
settings, a formula's formatted stream, an inactive formula's streams (a
formula stored for an option that is off, never evaluated, so not a use),
a layout folder's or separator's keys (never shown, so not a use; that is
OpenMaker's choice), and a setting kept for an option that is off. Derived
structures the file stores are read as uses, not checked and dropped, so
that one that disagrees with what it is derived from cannot make an object
look unused: a layout's field index (each entry a use of the field it
names, held by the object it names, at `field index`), the layout index's
table occurrence (`layout index: table occurrence`) and an occurrence's
relationship index (`relationship index`, the related occurrence and the
relationship). The other indexes name only a catalog's own members or a
layout's own objects.

Keys with no meaning in the specs are accepted only in the one form every
observation shows, byte for byte; any other form is an anomaly: a script's
and folder's `13` (`00 00 00 00`), a field's `26` (`00 00 00 00`), a
layout's and table view's `16` (`00 00`), `17` and `21` (empty), a
conditional format's `06` (empty) and the formats' count `04` (two bytes,
the number of formats), a field index entry's value (empty, or one of `00`
`02` `09` `0a` `0d`), and the counters `05, 00` and `03, 00` of a layout
and `05, 00` of a script's step data (a key string). A layout without
references holds an empty list at `01, 00`, which is accepted.

A test generates a file holding every structure the readers know, checked
against the readers' own lists (`read::Structure` and `access::Declared`,
each generated with its enum). For every node in it, it makes a list a
leaf, a leaf a list, cuts the last piece from a value stored in pieces,
adds an unknown key and sets a value beside keys, one at a time. Each is
an error the read must notice (it is then not clean, with no target not
found, nothing listed whole and nothing known unread), unless it lies
inside a subtree declared by spec or reported as not decoded, or stores a
value in pieces whole; a read still clean must give the same result byte
for byte; a value in pieces is stored whole as its assembled value, which
must give the same result. Removing a node must leave the same assertions
true for a read not clean. In a clean one, uses are compared as a
multiset of holder, place and target: a use must not appear except on a
holder the removal made where the node was (a folder whose flags are
removed reads as a layout), none may be lost except from a holder whose
member held the node, and no target may be left not found but what was
removed (`design_refs::tests::completeness`). A use carries no stored
path, so a lost use is excused for any node of its holder's member (an
option beside a value can turn it off), not only for the node storing it:
a reader that loses a use when an unrelated key of the same member is
removed would pass.

**References by name.** Never resolved; each is listed with the kinds the
name can be:

| Entry | Can name | Source |
|---|---|---|
| Perform Script, Perform Script on Server, Perform Script on Server with Callback, by name | a script, or another file's script as `datasource::script` | script-runtime.md 3.6; script-steps.md 12.1 |
| Perform Script on Server with Callback's callback by name | the same | script-steps.md 12.1 |
| Go to Layout, Go to Related Record: layout by name or number calculation (the stored layout key is then not counted) | a layout | script-steps.md 11.8 |
| Go to Related Record: table by calculation | a table occurrence | script-steps.md 12.4 (ledger F114) |
| Set Field By Name, Replace Field Contents by Name | a field, through its occurrence | script-step-params.csv (`kFieldSpecByCalc`); script-steps.md 12.4 |
| Go to Object, Set Web Viewer, Refresh Object, Perform JavaScript in Web Viewer, Refresh Portal: object name | a layout object | script-step-params.csv |
| Execute FileMaker Data API: the request | layouts, table occurrences, fields, portals by object name; the request's script keys are ignored | Claris help, Execute FileMaker Data API |
| Perform SQL Query by Natural Language | fields; table occurrences when the tables are given by name or by DDL, or the options as JSON (whose `data tables` can name them) | Claris help; script-step-params.csv (Tables slot 8, Options slot 15); script-steps.md 12.2 |
| Perform Find by Natural Language | fields, through their occurrences | Claris help |
| Generate Response from Model, Perform SQL Query by Natural Language: Perform JavaScript in Web Viewer | a web viewer, by object name | Claris help, Generate Response from Model; script-step-params.csv (`LLMWebScript`, slot 20) |
| Generate Response from Model: tool definitions | custom functions | Claris help; calc-functions.md (`GetToolDefinitions`) |
| Open URL | a script, in an `fmp://` URL's `script` parameter | Claris help, Open URL and Opening files using a URL |
| Perform AppleScript | scripts, layouts, tables, occurrences and fields, through FileMaker Pro's AppleScript dictionary (inferred) | docs/re/architecture.md (`fmpro.sdef`) |
| Send Event | the same as Perform AppleScript: an Apple event sent to FileMaker Pro itself (inferred; Send Event names no restriction on its target, and FileMaker Pro receives Apple events) | Claris help, Send Event and Receiving Apple events |
| A web viewer allowed to perform scripts from JavaScript | a script (`FileMaker.PerformScript`) | layout-model.md 9.6 |
| A button bar's active segment calculation | a segment, by object name | layout-model.md 5.5.1 |
| OnWindowTransaction's field name | a field | file-metadata.md 3 |
| `Evaluate`, `IsValidExpression` | anything a calculation can name | calc-encoding.md 3.1 (`dc`); calc-functions.md |
| `GetField` | a field, through its occurrence | calc-encoding.md 3.1 (`dd`) |
| `ExecuteSQL`, `ExecuteSQLe` | table occurrences and their fields | calc-functions.md |
| `GetLayoutObjectAttribute` | a layout object | calc-functions.md |
| `GetRecordIDsFromFoundSet` | a table occurrence or a portal's object name | Claris help |
| `GetFieldsOnLayout` | a layout | Claris help |
| `GetTableDDL` | table occurrences | Claris help |
| `GetToolDefinitions` | custom functions | calc-functions.md |
| Design functions | by function: value lists, scripts, layouts and their objects, fields, tables and occurrences | calc-functions.md, Design functions |
| Plug-in functions | anything | not knowable |

Perform Script, Perform Script on Server and Perform Script on Server
with Callback, in a script or a layout button, name the script the
runtime performs, picked as the runtime and `get_layout`'s button
actions pick it (`ScriptStep::script_target`, script-runtime.md 3.6): By
name's calculation in slot 2; else a name calculation in slot 1 when the
step stores no script key (an older by-name form), read for its
references like slot 2's; else the stored key, which a button's step is
read for whatever its `kScriptKey` flag says, of another file when
`kFileReference` is set. Only what is picked counts: By name with no
calculation is a use of its stored key, not a reference by name, and a
key beside a name calculation is not a use. The pick decides only the
script use: slot 2's calculation is read for its references whatever is
picked. When slot 1's name is picked and slot 2 holds a calculation too,
the runtime does not evaluate slot 2's, so its references are recorded
at `Specify by name (not evaluated)`, apart from the name performed by.
A step storing a slot-1 name without a script key, and By name with no
calculation, come from damaged or unusual files; FileMaker has not been
measured on either, so for them the analysis agrees with OpenMaker's
runtime, not verified parity.

A step that names objects in its own parameters is counted, as Execute
FileMaker Data API is. A request a step sends over the network to any
server, this file's host included (Insert from URL, Execute URL, Open URL
with an http address), is not: nothing in the step's stored data
identifies the target as this file. Insert from URL supports http, https,
ftp, ftps, sftp, file, smb, smtp, smtps, ldap and ldaps, and no other
protocol (Claris help), so not `fmp`; Execute URL makes a REST call
(script-steps.csv). FileMaker Pro sends DDE commands but does not receive
them (Claris help), so Send DDE Execute is not in the table.

**Bounds.** A hostile file cannot make the build unbounded. Before a
reader decodes anything sized by the file (a member, a script, a formula,
a step's data, a shared value), it charges the stored bytes and nodes
against the work budget, sizing them no further than the budget left; a
layout is decoded from its member alone, so the layout decoder reads no
theme, font or image outside the charge. Formulas are decoded within
`om_formula`'s limits and walked without recursion; a script is read up to
20,000 steps; a value that steps naming one data key share, a step's
unexplained data and its line count are each decoded once per script and
charged once, and a cache hit does no work. A Perform Script-like step's
script is picked once per script for each descriptor, within the charge
for its line count, which reads the same data. Every coverage entry is
charged to the entry budget, and past the first 20 of their kind they are
counted, not kept. Lookups among many keys (a script's step data, a
layout's object attributes) go through one map per list, not a scan per
key. The build stops after 1,000,000 references, unread places and
references by name together (`MAX_ENTRIES`) or 50,000,000 units of work
(`MAX_WORK`), and says where in `stopped`: the file was then not read
cleanly.

The budgets bound work and memory up to a constant factor, not exactly. A
unit of work is a stored byte or node charged before it is decoded, a
step, an object, or a node of the final walk; each unit stands for a
bounded number of operations. Some work proportional to what was already
charged is not charged again: listing a list's children into handles,
building the map of a list's keys, sizing a subtree (counted only up to
the budget left), the walk's stacks (as deep and wide as the tree), and
the marks (one per stored node). Memory is bounded by the size of the
stored catalogs, which the tree already holds, plus the kept entries.

**No reference found.** `unused_objects` lists the tables, fields,
occurrences, layouts, scripts, value lists, custom functions and data
sources for which no reference from another object was found in what was
read, each with the finding `no_reference_found`, and per kind
`nothing_known_unread`. A reference an object holds to itself (a script
that performs itself) is not counted. Every reference counts, whatever
its `script_role`: a script that only Validate Scripts names is not
listed. A file with custom menus, as every shipped template has, has
`nothing_known_unread` false for every kind. A layout reached only from
the layout menu has no reference.

**What can still make a finding wrong.** Even after a clean, consistent
read with nothing known unread:

- a reader that reads a well-formed value wrongly: the tests catch stored
  data that is not read or does not read, not a decoder that misreads it;
  the decoders follow the specs and have not all been compared with
  FileMaker;
- a subtree declared by spec and not read key by key (a catalog index, the
  file status, privilege set access settings, a layout's own object
  indexes), or a key accepted in its observed form whose meaning is not
  known;
- a design change the modification counts do not show (above);
- a use OpenMaker chooses not to count: what a layout folder or separator
  stores, a privilege set's per-object access, a request a step sends over
  the network to any server, this file's host included;
- whatever names an object from outside the file: another file's scripts
  and layouts, a client of the Data API or OData, a plug-in.

**Call chains.** A reference to a script carries what its holder does
with it, `script_role`, from the step's specification. Every step whose
parameter schema stores a script has one (a test checks the list against
the schemas):

| Step | `script_role` | Source |
|---|---|---|
| Perform Script (1), and a button's | `performs` | script-steps.md 4.1 |
| Perform Script on Server (164); Perform Script on Server with Callback (210), its script | `performs_on_server` | script-runtime.md 3.6; script-steps.md 12.1 |
| 210, its callback; Execute URL (224), its callback | `installs` | script-steps.md 5, 12.1, 12.2 |
| Install OnTimer Script (148) | `installs` | script-step-params.csv |
| Configure Region Monitor Script (185), Configure Local Notification (187), Configure NFC Reading (201) | `installs`; the key is not decoded and is reported unread | script-step-params.csv, script-steps.csv |
| Validate Scripts (239) | `names`: the scripts go to an AI model to be checked, none is performed | script-steps.md 12.2 |
| A script trigger: a layout's, a layout object's or the file's | `installs` | layout-model.md; file-metadata.md 3 |

`script_calls` follows only `performs` and `performs_on_server` between
scripts of this file, in either direction, transitively: each script
reached once with its least `depth`, every perform among them with its
step, and each cycle as the scripts on it (at most 100, then
`cycles_truncated`). Each script is walked once, so a cycle ends the walk.
The references between a script walked and another script that are not
performs (`installs`, `names`) are listed in `other_references` and not
followed: they are uses, which `find_uses` shows, not calls. Buttons,
triggers and menus that perform a script are in its `find_uses`, not its
callers.

**Measured.** Over the 66 FileMaker Pro 26 templates (6 starter solutions
in 11 languages): 9,350 objects (209 tables, 2,354 fields, 209
occurrences, 143 relationships, 231 layouts, 5,544 layout objects, 198
scripts with 935 steps, 264 value lists, 198 privilege sets) and 264
custom menus; 10,210 references, every one resolved: 6,261 from 4,950
formulas and the other places, and 3,949 from the derived indexes (2,739
field index entries and 407 field index branches, 231 layout index
occurrences, 286 related occurrences and 286 relationships of the
occurrences' relationship indexes); the 264 custom menus' items not
decoded; 121 references by name, all Go to Object's object names. 60
files read cleanly; the six Korean files do not, each for one anomaly:
`[2, 0e]`, whose one key `4c` is an empty list the specs do not describe
(`crates/om-data/tests/design_refs_corpus.rs`, ignored by default).
The results have not been compared with FileMaker's Database Design
Report or with FMPerception.

**Limits.** The analysis is of the file's current design: a past revision
needs the store's design history (server-storage.md 9). There is no
security review. Each command downloads every design catalog and builds
the graph again. A catalog the host does not give an account is listed as
`unavailable` and the file is not read cleanly; whether FileMaker Server gives `[23, 2]` and `[64]` has
not been measured. Catalogs outside the list above (themes, fonts, the
image library and image streams, base directories, accounts) are taken to
name no design object. A Go to Related Record step's layout in another
file and the objects of other files are not followed. What a layout
folder or separator stores (a separator keeps a table occurrence) is not
counted as a use, since it is never shown; that is OpenMaker's choice.
Whether FileMaker Server answers a single-key download of `[cat, 1, fc]`,
which the consistency check uses, has not been measured; if it does not,
results from it are `consistent: false`. The findings say what was read,
not what the file holds: the stronger guarantee is
[#722](https://github.com/OpenMaker-Dev/openmaker/issues/722).

## Command line

```sh
export OPENMAKER_HOST=127.0.0.1 OPENMAKER_FILE="Tasks.fmp12" OPENMAKER_ACCOUNT=Admin
export OPENMAKER_PASSWORD_FILE=~/.config/openmaker/password   # or OPENMAKER_PASSWORD
export OPENMAKER_CA_CERT=/path/to/server-ca.pem                 # a private CA, or the server's own certificate

om-author capabilities
om-author inspect --include scripts,tables
om-author get-script --script-name Greeting > greeting.json
# edit the "source" text into greeting.txt, then:
om-author plan  --script script:5@Tasks.fmp12 --source greeting.txt --expected-revision sha256:...
om-author apply --script script:5@Tasks.fmp12 --source greeting.txt --expected-revision sha256:...
om-author inspect --include tables          # each table's ref and fields_revision
om-author plan-field   --table table:32769@Tasks.fmp12 --name "Follow up" --type date --expected-revision sha256:...
om-author create-field --table table:32769@Tasks.fmp12 --name "Follow up" --type date --expected-revision sha256:...
om-author get-layout --layout-name Tasks    # objects, frames and the layout's revision
om-author plan-placement --layout layout:1@Tasks.fmp12 --field-name "Follow up" --frame 110,80,200,20 \
    --label "Follow up" --label-frame 20,80,80,20 --expected-revision sha256:...
om-author place-field --layout layout:1@Tasks.fmp12 --field-name "Follow up" --frame 110,80,200,20 \
    --label "Follow up" --label-frame 20,80,80,20 --expected-revision sha256:...
echo '{"version":"openmaker.authoring/v1","command":"capabilities"}' | om-author request
om-author run-script --script-name Greeting --parameter agent   # run it on the host, wait for the result
om-author complete-calculation --text 'Left ( Tasks::Ti' # names completing the one typed at the end
om-author find-uses --field-name Title --table-name Tasks   # every decoded use, with coverage
om-author find-uses --script script:5@Tasks.fmp12           # the same for a script, by its reference
om-author broken-references                 # references whose target was not found among the objects read
om-author unused-objects --kinds script,layout
om-author script-calls --script-name Greeting --direction callers
om-author get-source --include scripts --max-bytes 5000000   # every script's text, one page
om-author get-source --cursor 'script:120@Tasks.fmp12'       # the next page
om-author search-source --text 'Set Field [ Tasks::Status'   # each place it occurs, with its step
om-author commands                          # every command and its parameters; no connection
om-author compare-designs --source Dev.fmp12 --target Tasks.fmp12   # two local files; no connection
```

`--host`, `--port`, `--file`, `--account` and `--password-file` override
the corresponding environment variables and config settings. See
[Manual configuration](#manual-configuration) for precedence. `commands`
needs no connection settings. `find-uses` names its object with
`--object REF` (a reference of any kind), with the option the other
commands take for that kind's reference (`--script`, `--table`,
`--field`, `--occurrence`, `--layout` or `--value-list`, refused when the
reference is of another kind), or by name; it refuses two objects rather
than dropping one. `--table` with `--field-name` is the field's table.
The exit status is 0 for a successful response (a valid `validate`, a
`run_script` whose last error is 0), 1 for an error response or another
`run_script` last error, and 2 for a usage error.

`cargo run -p om-author --example edit_script`, `--example create_field`
and `--example place_field` run the whole flows against an OpenMaker
Server in the same process, on a synthetic file. `edit_script` ends by
running the applied script with `run_script` at the revision it applied;
the last two restart the server and store a value in the new field
through the desktop client's record writes. `place_field` creates a text field, places it with a label
on a Form layout, and reads the layout back after the restart.

## MCP server

`om-author mcp` serves every command of the catalog as an MCP tool over
stdio with the official Rust SDK (`rmcp` 3.9), under the name `om-author
commands` gives it as `mcp_tool` (`openmaker_capabilities`,
`openmaker_place_field`, `openmaker_commands` and the others). A tool's
arguments are the command's params; its result is the JSON response as
structured content, marked as an error when `ok` is false. Protocol
revisions: **2026-07-28** (stateless `server/discover`, per-request
`_meta`) and **2025-11-25** (`initialize`); no others are offered. stdout
carries protocol messages only. Consecutive read-only tool calls reuse one
authenticated reading connection (`om_provider::NativeProvider`) with
on-demand related files and layout/theme indexes; each read still fetches its
target from the host and reopens fresh whenever the host reports a change
notification or drops the connection. Every write command drops the reading
connection, executes on a dedicated connection, and reads its verification back
over a new connection.

Starting MCP, listing its tools and calling `openmaker_commands` need no
connection settings or credentials. They are loaded when the first tool
needs the file. Missing configuration is that tool's structured error;
the MCP session stays open so discovery still works. Restart the MCP server
after editing a configuration it has already loaded.

See the [Quickstart](#quickstart) for MCP registration commands and the first
tool call. The MCP server uses the same config file and environment as the CLI.

## How writes reach the file

On OpenMaker Server, writes go through its **authoring extension**: one Perform
transaction, opcode 240. It is not a FileMaker transaction, and it is sent
only to a host that claims it: the client first asks the server object
`_is_a("IDL:OpenMaker/Authoring:1.0")`, CORBA's built-in type check, as for
OpenMaker's file list ([hosted-file-list.md](hosted-file-list.md)).
A host without the interface answers `false` (FileMaker Server 26.0.3 did
for the file list's interface) and is never sent the transaction; a host
that claims it but answers with a lone status 3 is treated as not having
it.

On FileMaker Server 26, `apply` locks the script member `[17, 5, S]` and
the index `[17, 1]` using the native catalog operations in
[Saving scripts to a host](re/scripts.md#saving-scripts-to-a-host-live-capture-2026-10-29).
It checks the script's revision and modification count while holding both
locks, then uploads the member with its edited steps and the otherwise
unchanged index with updated stamps. It reads back both nodes before
releasing the locks, and verifies the script from a fresh connection.
The native protocol provides no disk-save confirmation. The two uploads
are separate, so a failure after an upload begins reports
`outcome_unknown` and may leave the script and index with different
stamps. A fresh `get_script` can confirm the member's content. The index
stamp is shared across scripts and cannot identify the earlier save.
If the same `apply` from the original revision finds the requested steps
already present, it returns `outcome_unknown` with
`member_content_matches: true` and `index_verified: false`. The retry
makes no writes. `unchanged` describes a no-op requested at the current
revision.

The extension does the edit on the host in a single commit and answers
with what happened:

1. The session must have the file open (status 100) and be logged in,
   and the account must be in the file's verified built-in [Full Access]
   set; every other account is refused (status 9). This is checked before
   the rest of the request is read (see Wire format).
2. The new definition must decode as a script of the same id whose steps
   nest, and differ from the stored one only in `04`, `05` and the stamp
   (status 5 otherwise).
3. Under the file's store lock, the stored definition's revision is
   compared: equal to the new one, nothing is written (`changed` false);
   not the expected one, status 306 with the current revision.
4. `[17, 5, S]` and `[17, 1]` are locked exclusively (type 10) for the
   session. A client holding either, as FileMaker Pro's Script Workspace
   holds an open script, refuses the edit (status 13, naming the holder).
5. The definition gets the stamp of re/schema-path.md 8.1 (`fc`
   incremented, `fc 01` the session's user name, `fc 02` the account,
   `fc 03` the host time); `[17, 1]` gets the same stamp when the file has
   one (none is created). Both are replaced in one journaled commit, and
   the `.fmp12` is rewritten and renamed over the old one before the
   reply. A failed save puts everything back (status 800, 809 or 810).
6. Other clients registered on the file get attention-2 notices for
   `[17, 5, S]` and `[17, 1]`, as the op62 releases would send; server
   script sessions read the scripts again.

A new field is Manage Database's save of one field (op60 `[08]` and
`[T, 5]`, op61 `[T, 3]` to exclusive, op13 `[T, 3]`, op62, op73;
re/schema-path.md 2.3), which op13 cannot confirm either, done on the host:

1. The account check of step 1 (status 9).
2. The type must be 1 to 5 and the name usable (status 5, 1300 "The
   specified name can't be used"); the table must exist (106).
3. Under the file's store lock, the field catalog's revision is compared.
   A field the request makes is already there under that name (an earlier
   request's answer was lost) and the revision is not the expected one:
   nothing is written (`changed` false, the field's id). Otherwise a
   revision other than the expected one is status 306 with the current
   revision, and a taken name status 12 ("Name already exists").
4. `[08]` and `[T, 5]` are locked for writing (type 9) and `[T, 3]`
   exclusively (10), the locks Manage Database holds while it saves. A
   client with Manage Database open, with the table's fields open, or
   editing a record of the table refuses the field (status 303, naming the
   holder).
5. The field is planned into the catalog as stored (above, "New
   fields"), with fresh UUIDs and the stamps; the catalog `[T, 3]` is
   replaced in one journaled commit, the schema the host serves is read
   again, and the `.fmp12` is rewritten and renamed over the old one
   before the reply. A failed save puts the catalog and the schema back
   (status 800, 809 or 810).
6. Other clients registered on the file get an attention-2 notice for
   `[T, 3]`, as the catalog's op62 release would send.

A field placed on a layout is Layout mode's save of the layout: FileMaker
Pro locks `[4, 5, L]` for writing with its modification count, upgrades it
to exclusive and uploads the whole layout with op13 (re/schema-path.md
2.3), which op13 cannot confirm either. Done on the host:

1. The account check of step 1 (status 9). A file hosted read-only is
   refused (810).
2. The layout must exist (105); the label must be one line of at most
   1,000 characters (5).
3. Under the file's store lock, the occurrence must still resolve to the request's expected base table (306 if it changed), including an already-applied retry. The layout member's revision is then compared.
   The request's objects already on top of the stack (an earlier
   request's answer was lost) and the revision not the expected one:
   nothing is written (`changed` false, their keys). Otherwise a revision
   other than the expected one is status 306 with the current revision.
4. The field must be one of the occurrence's table of this file (102) and
   not a container (5); the placement is planned as above, a frame or label
   that cannot be used is status 5 and a layout or position this version
   does not edit status 3.
5. `[4, 5, L]` is locked exclusively (10). A client holding any lock on
   it, as FileMaker Pro does while it saves the layout, refuses the
   placement (status 304, naming the holder).
6. The objects get fresh UUIDs and the layout its stamp; the member is
   replaced in one journaled commit, the schema the host serves (layouts
   included) is read again, and the `.fmp12` is rewritten and renamed over
   the old one before the reply. A failed save puts the layout and the
   schema back (status 800, 809 or 810).
7. Other clients registered on the file get an attention-2 notice for
   `[4, 5, L]`.

### Wire format

Requests and replies use the RCTransaction push order (the receiver pops
from the end). A request is the 20-byte header (opcode 240, the file id)
and, popped in this order: `u16` version (1), `u8` operation, then the
operation's fields.

| operation | fields (pop order) | OK reply fields (pop order) |
|-----------|--------------------|-----------------------------|
| 1 Describe | none | `u32` operations (bit 2: replace steps, bit 3: create field, bit 4: place field, bit 5: describe security, bit 6: create layout, bit 7: place button, bit 8: place button step, bit 9: save, bit 11: set object frames, bit 12: delete objects, bit 13: duplicate layout, bit 14: delete layout, bit 15: place text, bit 16: Layout Setup, bit 17: layout width, bit 18: field control, bit 19: part options, bit 20: set text, bit 21: place portal, bit 22: change parts, bit 23: Layout Setup with margins, bit 30: set object anchors), `u8` may author, `u32` largest definition |
| 2 Replace script steps | `u32` length, the new definition as a wire slot list (one child of a root), 32-byte expected revision, `u64` script id | `u8` changed, 32-byte stored revision |
| 3 Create field | `u64` table id (its key read big-endian), 32-byte expected fields revision, `u8` data type (1 text, 2 number, 3 date, 4 time, 5 timestamp), name, comment (empty for none), strings in the trailing-`u32` SCSU form | `u8` changed, `u64` field id (its key read big-endian), 32-byte stored fields revision |
| 4 Place field | `u64` layout id, 32-byte expected layout revision, `u64` expected base-table id, `u64` occurrence id, `u64` field id (keys read big-endian), the frame as four `u64` IEEE-754 bit patterns (top, left, bottom, right, points), `u8` label (0 none, 1), and with one the label's text and its frame | `u8` changed, `u64` field object key, `u64` label object key (0 for none), 32-byte stored layout revision |
| 5 Describe security | none | three lists, each a `u32` count: accounts (record key as `u8` length and bytes; then name, kind (`u8`), active, must-change-password and privilege set key, each a presence `u8` and the value), privilege sets (key; name, record flags as `u8` length and bytes, at most 16, password days `u16`, each optional) and extended privileges (key; optional keyword; a `u32` count of set keys). A count past the bytes left is malformed; a catalog whose reply would pass 1 MiB is refused with status 3, and one the host cannot read with 802 ("Unable to open file", `status::UNREADABLE`; OpenMaker's choice) |
| 6 Create layout | 32-byte expected layout index revision, `u64` occurrence id (its key read big-endian), `u64` id of the layout whose theme and width it takes (0: the first in the order with a theme), the name, the 16-byte UUID the layout gets (the request's identity) | `u8` changed, `u64` layout id (its key read big-endian), 32-byte stored layout index revision |
| 13 Duplicate layout | 32-byte expected layout index revision, `u64` layout id (its key read big-endian), the 16-byte UUID the copy gets (the request's identity) | as 6 Create layout: `u8` changed, `u64` the copy's id, 32-byte stored layout index revision |
| 14 Delete layout | 32-byte expected layout index revision, `u64` layout id | as 12 Delete objects: `u8` changed, 32-byte stored layout index revision |
| 7 Place button | `u64` layout id, 32-byte expected layout revision, `u64` script id (the script's serial id), the frame as four `u64` IEEE-754 bit patterns (top, left, bottom, right, points), the label, `u8` parameter (0 none, 1), and with one the parameter's formatted and Polish streams, each a `u32` length and the bytes (at most 64 KiB each) | as Place field: `u8` changed, `u64` button object key, `u64` 0, 32-byte stored layout revision |
| 8 Place button step | `u64` layout id, 32-byte expected layout revision, the frame as four `u64` IEEE-754 bit patterns (top, left, bottom, right, points), the label, `u16` step id, `u16` value, `u32` flags, the 14 `mReserved` bytes, `u32` length and the step's data subtree as a wire slot list (one child of a root; length 0 for none, at most 64 KiB) | as Place field |
| 9 Save | none | none. The host writes the file now if it holds changes the disk lacks, and answers OK only when the disk holds them all; a failed write is status 800, the changes kept in its memory for the next save. A read-only file is status 3. The desktop's script catalog save asks for it after its op13 uploads, whose reply says nothing about the disk (re/schema-path.md 3.3) |
| 11 Set object frames | `u64` layout id, 32-byte expected layout revision, `u32` count (1 to 1,000), then each object's key (`u64`) and its frame as four `u64` IEEE-754 bit patterns (top, left, bottom, right, points) | `u8` changed, 32-byte stored layout revision |
| 12 Delete objects | `u64` layout id, 32-byte expected layout revision, `u32` count (1 to 1,000), then each object's key (`u64`) | `u8` changed, 32-byte stored layout revision |
| 15 Place text | `u64` layout id, 32-byte expected layout revision, the frame as four `u64` IEEE-754 bit patterns (top, left, bottom, right, points), the text | as 4 Place field: `u8` changed, `u64` the text object's key, `u64` 0, 32-byte stored layout revision |
| 16 Layout Setup | `u64` layout id, 32-byte expected layout revision, `u64` view flags `f1`, the name, `u8` hidden from the layout menus | as 11 Set object frames: `u8` changed, 32-byte stored layout revision |
| 17 Layout width | `u64` layout id, 32-byte expected layout revision, `u64` the width's IEEE-754 bit pattern (points) | as 11 Set object frames: `u8` changed, 32-byte stored layout revision |
| 23 Layout Setup with margins | as 16, then the fixed page margins as four `u64` IEEE-754 bit patterns (top, left, bottom, right, points), in one commit | as 11 Set object frames: `u8` changed, 32-byte stored layout revision |
| 18 Field control | `u64` layout id, 32-byte expected layout revision, `u64` object key, `u32` display type, `u64` value list key, `u8` whether the value list is given (0: keep the object's) | as 11 Set object frames: `u8` changed, 32-byte stored layout revision |
| 19 Part options | `u64` layout id, 32-byte expected layout revision, `u64` part key, `u64` `PartDef.flags`, `u32` page break after every N (0: none), `u64` break field's occurrence id (the layout's own), `u64` that occurrence's base table id, `u64` the field id, `u8` whether the break field is given (0: keep the part's) | as 11 Set object frames: `u8` changed, 32-byte stored layout revision |
| 20 Set text | `u64` layout id, 32-byte expected layout revision, `u64` object key, the new words (string) | as 11 Set object frames: `u8` changed, 32-byte stored layout revision |
| 30 Set object anchors | `u64` layout id, 32-byte expected layout revision, `u64` object key, `u32` anchor flags (bits 28–31) | as 11 Set object frames: `u8` changed, 32-byte stored layout revision |
| 21 Place portal | `u64` layout id, 32-byte expected layout revision, `u64` expected base-table id, `u64` occurrence id, the frame as four `u64` IEEE-754 bit patterns (top, left, bottom, right, points), `u32` rows, `u32` count (1 to 20), then each field id (`u64`) | as 4 Place field: `u8` changed, `u64` the portal's key (its fields have the keys after it, in order), `u64` 0, 32-byte stored layout revision |
| 22 Change parts | `u64` layout id, 32-byte expected layout revision, `u8` action (1 add, 2 delete, 3 resize), `u64` part key (0 for add), `u32` part type, `u64` the size's IEEE-754 bit pattern (points; 0 for delete) | as 11 Set object frames: `u8` changed, 32-byte stored layout revision |
| 24 Value list values | `u64` value list id, 32-byte expected member revision, `u32` count of values (at most 10,000), then each value (a string; at most 10,000 characters in all, none holding a return) | as 11 Set object frames: `u8` changed, 32-byte stored member revision |

Every reply pops `u16` status, `u16` version and the message string
first; a refusal then pops `u8` and, when it is 1, the 32-byte current
revision. A reply holding only a status is a host without the extension.
Statuses use FileMaker's numbers where one fits: 0 OK, 3 unsupported, 5
invalid, 9 insufficient privileges, 12 name already exists, 13 in use, 100
file not open, 102 no such field, 104 no such script, 105 no such layout,
106 no such table, 108 no such value list, 303 schema in use, 304 layout in use, 306 revision
mismatch, 800/809/810 save failed, 1300 name can't be used.
One request carries at most 1 MiB of definition, within the host's 2 MiB
request limit, and a field name of at most 100 characters and a comment of
at most 10,000, a label of at most 1,000 and a layout name of at most 100. OpenMaker Server answers a
request in this order. A version or operation it does not know is status 3.
Then, from the version and operation alone, before the operation's fields
are read, it checks the caller for what the operation needs: the file open
in this session (status 100) and a login (9), and for every operation but
Describe an account in the file's [Full Access] set (9). Only then are the
fields read, so it never reads a definition from a caller that may not send
one, and a malformed request from such a caller gets that refusal, not the
CORBA system exception `MARSHAL`. It reads a new definition into its tree
once, within what the client's address may still hold of the server's
memory for clients' uploads (`--upload-memory-mib`, record-writes.md): up
to 256 times the request's size plus 64 KiB while it reads. The tree stays
charged while the request is served, and what decoding it as a script takes
is charged before it is decoded: about twice the tree, a step for each
descriptor, and the step data the steps name twice again, once however
many steps name it, since decoding shares it between them
([#149](https://github.com/OpenMaker-Dev/openmaker/issues/149)). Past
either the request is
refused with the CORBA system exception `IMP_LIMIT` before anything is
applied. The order and the limit are OpenMaker's choice. A client sends an
operation only when Describe lists its bit, so a host that predates field
creation, placement, reading security, new layouts or moving objects is
never sent operation 3, 4, 5, 6, 7, 8 or 11.
Operation 5 is checked against the file's own account (see Reading
security), not the server's grant, before anything else is read. The
codec is `om_protocol::authoring`; the host side is `om-server`'s
`authoring.rs`, the client `om_provider::NativeProvider`'s
`script_authoring`, `field_authoring`, `layout_authoring`,
`layout_creation`, `object_editing`, `script_definitions`, `field_catalog`,
`layout_members`, `layout_member`, `layout_index`, `replace_script_steps`,
`create_field`, `place_field`, `create_layout_on_host`, `set_object_frames`,
`place_button` and `place_button_step`; the shared planners are `om_data::field_catalog`,
`om_data::layout_placement`, `om_data::layout_catalog` and
`om_data::layout_objects`, the encoders `om_layout::encode`.

## Limits

- **Hosts.** FileMaker Server 26 supports `apply` for existing script
  steps under [Full Access]. The other design edits still require OpenMaker
  Server. `get_security` also requires OpenMaker Server, since reading
  security needs the extension ([Reading security](#reading-security)),
  and the choice commands need a window (Records, below); the other
  commands work.
  `run_script` sends the request FileMaker Pro sends for Perform Script
  on Server, which FileMaker Server answers too, but it has been run
  against OpenMaker Server only (in process, on a synthetic file).
  A native script-step save was verified by fresh read-back on FileMaker
  Server 26.0.3. Opening or running the changed script in FileMaker Pro
  and its persistence after a server restart were not measured.
  One case has been checked in FileMaker Pro 26
  (issue #166): a stored Text field from `create_field` and its edit box
  from `place_field`, without a label, on a Form layout of a copy of a
  starter solution. The file passed Check Consistency and opened without a
  warning; Browse showed the edit box on first open, before any visit to
  Manage Database or Layout mode, and its value stayed after reopening;
  Manage Database and Layout mode showed the field and its binding; and
  after FileMaker Pro saved a field comment and moved the box, the file
  passed Check Consistency again and kept all of it. Earlier placements
  without the part list entry were not shown in Browse. The 14-point-high
  box clipped its unfocused text under the theme's padding, a limit of the
  frame chosen, not of the placement. Other field types, labels, layouts
  and script edits have not been opened in FileMaker Pro.
- **Records.** `list_choices` reads records, as above; no other command
  does.
- **Design analysis.** It reads only what [Design analysis](#design-analysis)
  lists, and says what it could not read. `choose_value_list_item` and `enter_other_value` are unavailable
  without a window.
- **Bulk source.** `get_source` and `search_source` read scripts, field
  formulas (with container storage paths and display names
  calculations), custom functions, the formulas and button actions of
  layouts and their table views, and value lists' and custom menus'
  formulas; privilege sets' record access calculations are not read yet
  ([#2207](https://github.com/OpenMaker-Dev/openmaker/issues/2207)), nor
  a custom menu item's action, whose stored step no reader decodes
  ([#703](https://github.com/OpenMaker-Dev/openmaker/issues/703)).
  Each page reads the catalogs again
  ([#1988](https://github.com/OpenMaker-Dev/openmaker/issues/1988)).
- **Operations.** Only replacing an existing script's steps and adding a
  stored text, number, date, time or timestamp field with the default
  options to an existing table. Creating, renaming, deleting, moving and
  duplicating scripts and folders, script options, tables, changing,
  renaming or deleting fields, calculation, summary, container and global
  fields, field options (auto-enter, validation, indexing, repetitions,
  storage), occurrences, relationships, value lists, custom
  functions and accounts are read-only here (`capabilities` lists them as
  unavailable); of value lists, only a custom list's values change
  ([Value lists](#value-lists)). On layouts, only the operations above:
  new, duplicated and deleted Form layouts; placing edit boxes of the
  layout's table, texts, portals of related occurrences with fields in
  their first row, and web viewers with a custom address (buttons are
  placed by the desktop's Layout mode);
  moving, resizing and deleting top-level objects; a field's control (the
  styles in [Field controls](#field-controls)), a text's words, Layout
  Setup, the width, part options and adding, deleting and resizing
  parts. A field is placed as an edit box. No other object kinds, no
  related fields outside a new portal,
  repetitions, styles, data formatting, tab order, triggers, conditional
  formatting or hide conditions; nothing placed in headers, footers,
  summaries, stored portals, tab or slide panels, popovers or groups;
  moving and resizing only as above (not between parts, not containers or
  their contents); no sub-summary parts or themes, and of new layouts only the
  Form layout above (no List, Table or Report layouts, no fields placed
  when it is made, no folders; no renaming outside Layout Setup). No
  script catalog changes (new, renamed, moved or deleted scripts); field
  changes need op73's record work (re/schema-path.md 7.2) and calculation
  fields their formulas compiled against the file's names.
- **New fields are not placed on layouts by `create_field`**, as FileMaker
  Pro's "Add newly defined fields to current layout" option would; place
  one with `place_field`. New edit boxes go at the end of the layout's
  tab order. Placement keeps the order of all existing entries. Where
  FileMaker Pro inserts a new field in an existing order is unmeasured.
- **Layout indexes.** The edit box's tab order entry at `[4, 5, L, 15]`
  refers to the same field object as its object index entry, and its
  attribute `07` records the new position (re/layout-model.md 10.5).
  Labels stay outside the order. Placed objects are unnamed. The layout
  catalog's index `[4, 1]` and its stamp are not changed. FileMaker Pro
  counted up its `fc` during a session that saved a field and a layout;
  which saves do so is not isolated.
- **One object per edit.** Edits to several scripts, and several new
  fields, are separate requests with their own revisions; there is no
  multi-object transaction.
- **Privileges.** Only accounts configured as [Full Access] on the server
  author. A file's finer privileges (script and layout access per
  privilege set, "Manage database, data sources, containers, and custom
  functions"; docs/re/session-identity.md 2) are not applied. FileMaker
  has no "Manage scripts" option: script access and "Allow creation of
  new scripts" govern scripts.
- **Running scripts** waits for the script: no Perform Script on Server
  without waiting or with a callback, no client timeout, and no way to
  stop a run from `om-author`. The result is text, as Perform Script on
  Server returns it. Runs cannot be undone, and a run whose answer is lost
  is not retried. The MCP server answers one tool call at a time, so the
  calls after a long run wait for it.
- **The desktop Script Workspace** saves a script's steps on OpenMaker
  Server and local files through the extension path shared with `apply`
  (`NativeProvider::save_script_steps`: the stored
  definition with the edited step list and step data, at the revision the
  scripts were read at). Its catalog changes (new, duplicated, renamed,
  moved and deleted scripts, script options) go through FileMaker Pro's
  own script save, not through this extension
  ([desktop-client.md](desktop-client.md), Script Workspace); `om-author`
  makes no catalog change.
- **Large files.** OpenMaker Server rewrites the whole `.fmp12` on each
  save; a save that takes longer than the client's 30-second read timeout
  is reported as `outcome_unknown`.
- **Comparing designs** reads files on this computer only, not a hosted
  file, and reads each whole: a large file costs its size in memory, and
  its records are decoded though not kept
  ([#772](https://github.com/OpenMaker-Dev/openmaker/issues/772)). It
  reports differences; it classes none by what every record must do (a
  field's type, a stored calculation), keeps no history, writes no text
  form, and deploys nothing. Objects holding step data (scripts, and
  layouts with a button or a table view that has step data) have no
  design revision, and a change in step data is reported without saying
  what in it changed, until step data is identified exactly per step
  ([#775](https://github.com/OpenMaker-Dev/openmaker/issues/775)).
  Leaving out step data covers the places the specs name for a stored
  password or key, not any other key that might hold one. A modification
  stamp on a member or a catalog's index is left out with everything
  below it, so content there is not compared; a file FileMaker wrote
  holds none. A tree held in
  memory with a value inline that the file stores in pieces compares as
  different from that file
  ([#777](https://github.com/OpenMaker-Dev/openmaker/issues/777)). Which
  differences FileMaker itself would see as changes is not compared with
  FileMaker; the grouping of the member lists `07` and the value lists'
  `06` as Derived, and the table view's step data `[4, 5, L, 0d, 05, O,
  11]`, which no starter file holds, are inferred (re/file-format.md 3.7,
  re/layout-model.md 10.14).
- **Not audited.** A dedicated security review of the extension and of
  OpenMaker Server's existing op13 handling (direct catalog uploads need
  the file's [Full Access] set; staged record uploads need only a session
  that may write the file, as below) is still to be done.

Structured authoring authenticates without requiring Browse layouts or tables.
Accepted source is aligned after parser normalization. On OpenMaker
Server, retrying the same normalized edit retains its stored revision
and reports already applied.
Direct native catalog uploads and schema-changing query instructions require the
file's [Full Access] set too; staging ordinary record edits keeps
its existing permissions. The native upload reply does not prove persistence.

Layout names and member revisions returned by `get_layout` come from one layout-catalog download. A concurrent rename can leave that observation older than the host, but cannot pair its old name with a newer revision. Placement readback also verifies the occurrence's base-table identity.

An already-applied placement retry still reaches the host's guarded table/revision check and fresh readback. A local match of occurrence, field and frame is not enough to report that the requested field is placed.
