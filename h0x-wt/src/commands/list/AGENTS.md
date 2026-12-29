# List command

Render the local skeleton before starting forge requests. The skeleton uses local repository data; network results fill rows after first paint. See the phase contract in src/commands/list/collect/mod.rs.

When adding a column or preview, decide which data is needed for the skeleton and which can arrive later. Plain list is a run-to-completion command, so even progressive forge work delays exit. A synchronous shell prompt must never touch the network; wt list statusline may fetch CI status because its host renders it asynchronously.

Measure first output with cargo bench --bench time_to_first_output list. Use wt-perf timeline for phase attribution; see benches/AGENTS.md.
