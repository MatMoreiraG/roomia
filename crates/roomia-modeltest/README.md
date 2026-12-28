# roomia-modeltest

This library grades a finished delivery and writes four linked JSON records.
It makes no provider calls. The running-sum fixture in
`tests/coordinator.rs` exercises both executable and file-only grading.

## Trust boundary

The caller supplies a reviewed `Problem` and trusted `Run` metadata. Use
`prepare` to create the visible workspace. Stop all writers before calling
`grade`. The collector copies only declared regular files into a private
snapshot. In a manifest, `answer` names a file and `out/` names a tree.
Links and special files are refused. The byte ceiling also bounds the total export.

The coordinator owns the oracle and computes outcomes. Never put expected
answers in visible files or mount the records in the sandbox. Treat output,
claims and submitted files as untrusted. `score` uses only the manifest and
evidence. Evidence includes a copy of the claims, checked against the
submission by `verify`. A different provider-reported `answered_by` leaves
`usable` and `coverage` null. The first observation has `repeat = 0`.

Call `probe` before scheduling executable work. The Linux x86-64 and arm64
backend needs bubblewrap, user namespaces, seccomp, ldd and system Python
3.11+, Node (`/usr/bin/node`) or sh. Other platforms return an isolation error for execution.
Only the interpreter, its libraries, the read-only snapshot and writable
scratch are mounted. Each invocation has wall, CPU, address-space, file-size
and combined stdout/stderr limits. This profile permits just one process
even when the manifest allows more. Only Node may start threads. Use a quota-limited temporary filesystem
for hostile workloads. The file-size limit applies per scratch file.

## Add a problem

1. Implement `Problem`. Include the prompt in `visible_files`, bind it with
   `input_hash`, and declare every essential and optional outcome. Set
   `skilled_minutes` to 1–15, 16–60 or 61–240 for levels 1, 2 or 3.
2. For code, specify `runtime` and `entry`. Send one input to `Session::run`
   with `Scratch::Fresh` or `Scratch::Reuse`. Each launch gets a new process.
   For documents omit both fields and inspect bytes with `Session::file`.
3. In `check`, compare observations to your independent calculation. Return
   one verdict per objective. Exercise two valid approaches, empty and
   near-miss deliveries, cheating attempts and replay before admission.

`Bundle::save` creates a private run directory with the records and hashed
objects, including case inputs and captured output. Keep it local.
Use `Record::parse` for untrusted records and `Record::bytes` for canonical
compact UTF-8 JSON with sorted keys. Records are capped at 1 MiB.
`verify` checks the SHA-256 chain and recomputes the score. Authenticating
the model and the origin of observations requires a trusted witness.

## Document family (`W1`)

`travel_notice` (`Family::Document`, levels 1–3) measures how exactly a model
applies policy documents in a fixed form. It does not measure writing quality.
The checker evaluates instructions and the decision table independently against
the same employee profiles, compares effective dates and contacts as sets, and
checks for retired or unadopted tokens outside the history section. It never
executes submitted bytes. Missing or malformed `claims.json` counts as an omission.
