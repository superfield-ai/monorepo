# Membership conformance vector

`single-session-membership.json` is data, not code. Each implementation
(`chord-server-rs` and the TypeScript `server/`) drives it with its own
runner over real WebSockets, so the two stay independent.

- `steps[].conn` names a connection. A connection is opened on its first use.
- `steps[].send` is the one frame that connection sends. `close: true` closes
  the socket instead.
- `steps[].expect` maps a connection name to the exact ordered list of
  `state` frames it must receive because of the step. A frame matches on
  `session` and `presence`.
- Nothing else may arrive on any connection, at that step or at the end.
