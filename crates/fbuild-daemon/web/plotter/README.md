# Serial Plotter Web Assets

`index.html` is the self-contained Serial Plotter page served by
`fbuild-daemon` at `GET /plotter` (FastLED/fbuild#1076 Phase 2,
`crates/fbuild-daemon/src/handlers/plotter.rs`, embedded via
`include_str!` following the same pattern as `../avr8js/app.js`).

The page has no build step and no external dependencies: all CSS and JS
are inline, and the chart is hand-rolled `<canvas>` drawing (no charting
library). It connects to the daemon's existing `/ws/serial-monitor`
WebSocket to receive serial data and to `POST /api/devices/list` to
populate its port selector — both endpoints already exist and are used
unmodified by other fbuild-daemon clients (the CLI's `fbuild monitor`
and `fbuild device` commands).

Numeric series are parsed from incoming serial lines Arduino-Serial-
Plotter style: whitespace/comma-separated numbers, with an optional
`name:value` label per token.

## Window and theme

`fbuild plotter` opens the dark plotter in the native `fbuild-plotter`
companion and falls back to the system browser if needed. Use `--browser`
to open directly in a browser or `--native` to require a desktop window.
The daemon serves identical dark content in both cases, independent of
the OS theme.

## JSONL mode

Run `fbuild plotter --port <port>`. **Auto** starts with Arduino parsing and
switches to JSONL on the first valid plot header. Choose **Arduino** or
**JSONL** to force a format.
For a bookmarked daemon URL, use `/plotter?format=jsonl&port=COM3`.
Each window subscribes as a distinct read-only client through
`/ws/serial-monitor?plotter=1`. Readers of the same port share the daemon's
serial connection. A late plotter receives the latest valid header for
that open port, then live rows. The daemon keeps no plot history for
replay and never inserts headers into ordinary monitor output. Repeat
headers periodically for readers connecting after the port closes or
when the original header was sent before the daemon started listening.

Send one JSON object per serial line, terminated by LF or CRLF.
The examples below show ordinary text mixed with two sensor layouts.

```text
boot after 42 ms
{"plot":"header","title":"Bench","names":["PIR","Range"],"units":["","cm"],"digital":[true,false],"interval_ms":200}
{"plot":"row","values":[0,73.5]}
{"plot":"row","values":[1,30]}
{"id":4,"result":{"uptime":830}}
{"plot":"header","names":["Motion","IR","IR edges"],"digital":[true,true,false],"units":["","","edges"]}
{"plot":"row","values":[1,0,18]}
```

Only `plot` and `names` are required in the header. Use 1–32 unique,
nonblank names. Optional `units` (strings) and `digital` (booleans)
must each match the number of names. Labels, units and title are limited
to 80 characters. The optional positive `interval_ms` gives **nominal**
sample spacing. The horizontal axis shows sample offsets otherwise.
Missing transmissions are not reconstructed.

Each row must contain exactly one finite number per channel, in header
order. Digital channels accept only numeric 0 and 1. Each gets its own
step trace with the number of high samples in the visible window.
Numeric channels scale independently and show the current value and
visible range. Count edges on the device to reveal activity shorter
than one reporting interval. A high sample count is not an edge count.

A changed valid header replaces the entire layout and clears the chart.
Repeating the same layout preserves history. Invalid tagged objects
count as rejected. Plain text, unrelated JSON and malformed JSON stay
in the monitor. Lines over 8192 characters are excluded from the graph
and truncated in the monitor. The rolling window holds 600 samples and
the monitor keeps up to 300 lines.

Pause freezes the JSONL chart while serial intake and raw output continue.
Resume catches up to the latest window. Clear keeps the current header.
Switching formats retains the schema until the connection changes.

Run the embedded parser test with Node.js available on PATH using
`bash test -p fbuild-daemon --test it -- test_plotter_route --include-ignored`.
