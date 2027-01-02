# AGENTS.md

## 1. Engineering Mindset

- **First-Principles Over Shortest Path**: Do not optimize for the fastest first compile or fewest lines of code. Identify the cleanest underlying mechanism first, then build the minimal implementation of *that* mechanism.
- **Proportionate Complexity**: Prefer native language and OS primitives over new dependencies, daemons, or abstractions. Never over-engineer simple changes, and never under-engineer core state, concurrency, or security paths.
- **Challenge Weak Premises**: If an existing pattern or proposed approach has a structural flaw (race condition, scaling cliff, broken trust boundary), call it out before implementing on top of it.

---

## 2. Pre-Code Design Gate (Non-Trivial Changes)

Before editing code that touches architecture, concurrency, IPC, persistence, lifecycle, or security, briefly verify these 4 questions (skip for trivial edits):

1. **Mechanism**: Are we using direct/event-driven primitives, or papering over the problem with polling, sleeps, retries, or string parsing?
2. **Source of Truth**: What is the single authoritative source of truth? Are untrusted or advisory signals strictly separated from authoritative state?
3. **Scale & Resource Bounds**: How do memory, processes, connections, file descriptors, and I/O behave under 100x–1,000x load?
4. **Failure Modes**: What happens on crash, restart, disconnect, timeout, partial failure, or concurrent execution?

If a design fails any check, revise the design before writing code.

---

## 3. Core Engineering Invariants

- **Event-Driven by Default**: Prefer blocking waits, signals, push channels, and OS/async notifications over periodic polling. Idle systems should stay idle. Every timer, interval, or `sleep` requires a clear justification.
- **Fail Closed on Uncertainty**: Never equate "unreachable", "timeout", "missing file", or "query error" with "succeeded" or "already terminated". Represent unknown or transitional states explicitly, and never auto-retry operations whose side effects are uncertain.
- **Single Source of Truth**: Never pass or store two mutable representations of the same fact. Derive secondary views from one canonical source.
- **Persist Before Side Effects**: For irreversible or resource-allocating actions, record intent durably before triggering external side effects, and design operations to be idempotent under retries.
- **Structured Boundaries**: Pass structured data across process, shell, and IPC boundaries instead of concatenating raw strings. Validate inputs and permissions at trust boundaries rather than relying on caller claims.
- **Clean Lifecycle & Concurrency**: Protect shared startup/teardown transitions against races. Ensure child resources and background tasks have explicit ownership and deterministic cleanup.

---

## 4. Anti-Patterns to Reject

- Adding `sleep()` loops or arbitrary delays to mask race conditions or wait for state changes.
- Swallowing errors, falling back silently to optimistic defaults, or masking root causes with blind retries.
- Duplicating state across layers without a clear reconciliation rule.
- Leaking implementation shortcuts into public APIs or persistent formats that are hard to undo.
- Declaring a task done after verifying only the happy path.

---

## 5. Verification & Reporting

Before reporting a task complete:

1. **Audit Shortcuts**: Explicitly list any added timers, polling loops, retries, or suppressed warnings and justify why a direct mechanism was not viable.
2. **Test Failure Paths**: Verify edge cases relevant to the change (concurrency, malformed input, disconnects, restarts, cleanup)—not just normal execution.
3. **State Trade-Offs Honestly**: Call out real constraints, environment assumptions, or intentional compromises plainly instead of glossing over them.
