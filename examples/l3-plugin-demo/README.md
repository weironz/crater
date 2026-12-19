# L3 plugin demo

A minimal, standalone external resource type for `crater`, speaking the L3
**protocol v1**. It adds one resource, `demo_file`, that manages a text file on
the machine running `crater`. Python 3 standard library only.

## Protocol in one minute

`crater` spawns the executable once per call, writes **one JSON line** to its
stdin, and reads **one JSON line** from its stdout (exit code 0).

| `op` request | response |
| --- | --- |
| `{"op":"describe"}` | `{"status":"described","protocol":1,"name":"demo_file","doc":"..."}` |
| `{"op":"observe","args":{...}}` | `{"status":"observed","observed":{"present":bool,"fields":{"k":"v"}}}` |
| `{"op":"diff","args":{...},"observed":{...},"upstream_changed":bool}` | `{"status":"diffed","change":{"kind":"ok"\|"create"\|"update"\|"destroy"\|"unknown",...}}` |
| `{"op":"apply","args":{...},"change":{...}}` | `{"status":"applied","outcome":"ok"\|"changed"}` |
| `{"op":"destroy","args":{...},"observed":{...}}` | `{"status":"applied","outcome":"ok"\|"changed"}` |

`create` / `update` carry `fields: [{"field","from","to"}]`; `unknown` carries
`reason`. Failures: `{"status":"error","message":"..."}`. The plugin's
`describe` must report `protocol: 1` and a non-empty `name`, otherwise it is
ignored. Reference types: `crates/crater-ir/src/plugin.rs`.

## Run it

Discovery looks for executables named `crater-plugin-*` in the blueprint's
`plugins/` directory, in `$CRATER_PLUGIN_DIR` (path list) and in
`$CRATER_HOME/plugins`. The executable bit must be set (Unix).

```sh
cd examples/l3-plugin-demo
chmod +x crater-plugin-demo
export CRATER_PLUGIN_DIR="$PWD"

cat > demo.blueprint.yaml <<'EOF'
name: l3-demo
resources:
  - demo_file:
      path: /tmp/crater-demo/hello.txt
      content: "hello from an L3 plugin"
EOF

crater plan  -f demo.blueprint.yaml   # shows the file will be created
crater apply -f demo.blueprint.yaml   # creates it
crater plan  -f demo.blueprint.yaml   # no changes
```

You can also drive the plugin directly:

```sh
echo '{"op":"describe"}' | ./crater-plugin-demo
```

## Notes

- Requires a `crater` build that includes L3 plugin support (v0.3.8 or later).
- The script has a `#!/usr/bin/env python3` shebang, so it runs on Linux/macOS/WSL.
  On Windows, wrap it in a `.cmd`/`.exe` named `crater-plugin-*`; `crater` spawns
  the file directly and does not interpret shebangs.
- The plugin runs on the control host, not on SSH targets.
- Known limitation in current `main` (checked against a v0.3.8 build): plugins are discovered by `plan` / `apply`, but `crater destroy -f` does not run plugin discovery, so a blueprint using a plugin type fails lint there (`未知资源类型`).
