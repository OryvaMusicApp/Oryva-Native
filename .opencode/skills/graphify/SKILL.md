---
name: graphify
description: Before editing Oryva-Native, locate affected code, callers and dependencies in the local Graphify graph.
---

Run from the repository root. If `graphify` is missing, install the tested CLI with `uv tool install 'graphifyy[sql]==0.9.135'`.

1. Run `graphify update .` when the graph is missing or sources have changed since indexing. This builds the local code graph without an LLM.
2. Run `graphify query "AudioEngine"` with the relevant symbol in place of `AudioEngine`. Use `--seed <path>` to narrow ambiguous matches, `graphify affected "Symbol"` for callers or `graphify path "A" "B"` for dependencies.
3. Check the returned files, actual callers and tests before editing. Search directly for missing references, especially Slint bindings, Android XML and generated code. A missing edge does not rule out a dependency.
4. Batch indexed edits; run incremental `graphify update .` once after the batch. Reserve `--force` for recovery. Keep `graphify-out/` local. Do not upload project files for semantic indexing.
