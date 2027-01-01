---
name: async-io-model
description: "How turso waits for I/O without async/await, and the bug it causes most - code above a wait runs a second time on resume. Use before you write, change or review any code that reads or writes pages or files in core/storage, core/vdbe, core/mvcc or core/io, or that contains return_if_io!, io_yield_one!, IOResult or a state enum. Use it too when a counter, list or page is changed twice, when a call blocks the thread, or to run several reads at once."
---
# Async I/O model

Turso uses cooperative yielding with explicit state machines instead of async/await.

## Types

```rust
pub enum IOResult<T> {
    Done(T),            // finished, here is the result
    IO(IOCompletions),  // wait for the completion, then call again
}
pub struct IOCompletions(pub Completion);
pub type IOResultOr<T> = Result<IOResult<T>, Box<LimboError>>;
```

A function returning `IOResult` is called repeatedly until it returns `Done`.

To wait for several I/Os at once, start each one in a `CompletionGroup` and yield the built completion. It finishes when all complete or one fails, can be nested, and can be cancelled with `group.cancel()`. A completion joins the group before its I/O starts, because the I/O can finish at once; one that is already started cannot join.

For pages, `read_page_into` does this. It makes the group on the first read that needs the disk, so the group stays `None` when all pages are in the cache:

```rust
State::Start => {
    // `group` and `pages` are kept outside this call: a read can yield first, to make
    // room in the cache, and this state then runs again from its top.
    for (slot, id) in self.pages.iter_mut().zip(ids) {
        let (page, _) = return_if_io!(self.pager.read_page_into(id, Some(&mut self.group)));
        *slot = Some(page);
    }
    self.state = State::Loaded; // before the yield
    if let Some(group) = self.group.take() {
        io_yield_one!(group.build());
    }
}
```

When a later read returns an error, drain the reads already started (`io.drain_completions(group.completions())`) before you return it. For other I/O, pass the group to `start_in_group(group, completion, |c| ...)` (`core/io/completions.rs`), which also finishes the completion when the I/O fails to start.

## Macros

- `return_if_io!(expr)` unwraps `Done(v)` to `v` and returns the `IO` variant to the caller.
- `io_yield_one!(c)` returns `Ok(IOResult::IO(IOCompletions(c)))`.

## State machines

Keep progress in a state enum, loop on it, and set the next state before each yield:

```rust
loop {
    match &mut self.state {
        State::Start => {
            let (page, completion) = start_read();
            self.state = State::WaitingForRead { page };
            io_yield_one!(completion);
        }
        State::WaitingForRead { page } => {
            let data = page.get_contents().to_vec();
            self.state = State::Processing { data };
        }
        State::Processing { data } => return Ok(IOResult::Done(process(data))),
    }
}
```

If a field is used in only one or two states, put it in those variants. Other states then cannot access it, and the flow is easier to follow. Loop indexes belong in the variant too (`ProcessingItem { idx, items }`), advanced only when changing state.

## Re-entrancy

When a call yields, the caller waits and then calls the function again from the top. Any state changed before the yield is changed again on the second call:

```rust
self.counter += 1;                          // runs on every re-entry
return_if_io!(something_that_might_yield());
```

Do the change after the yield returns, or move to a new state before yielding and make the change in that state:

```rust
return_if_io!(something_that_might_yield());
self.counter += 1;  // reached once
```

Typical bugs: `vec.push(x)`, `idx += 1`, or `map.insert(k, v)` before a `return_if_io!` repeat on each re-entry.
