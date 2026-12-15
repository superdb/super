//! SuperDB's HTTP service and MCP server (P4-8 and P4-10; not yet
//! ported).
//!
//! This crate will hold the port of Go's `service`: the `super db serve`
//! HTTP server on axum and tokio (P4-PLAN.md, decision 1), with its
//! routes, CORS, gzip request bodies, content negotiation, query results
//! streamed from queries that run on the runtime's own threads, the SSE
//! event stream, `/status` and `/version`, the portfile, JWT (RS256)
//! authentication and Go's error kinds mapped to HTTP status codes
//! (`service/srverr`).  It will also hold `service/mcp`, the MCP server
//! (JSON-RPC over stdio and Streamable HTTP) behind `super db mcp`.  Async
//! code lives only here: the database it serves (`superdb-db`) is
//! synchronous.  The service must shut down gracefully on SIGINT and
//! SIGTERM, letting in-flight writes finish or abort cleanly.
