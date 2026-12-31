# Archive Finalization Owns Loading Plugin Mutations

Durable Loading Plugin creation and removal belong in Archive Finalization so publication safety and an authoritative mutation fact for each action stay behind one run phase boundary. CAO uses the `cao-archive` port of bethutil over `ba2` for selected-profile settings, read-only Archive and plugin discovery, and naming. bethutil's void mutators exposed neither publication receipts nor mutation facts, so later directory inventories could not classify their effects reliably; `cao-archive` therefore supplies Dummy Plugin bytes but performs no Loading Plugin mutation itself. Creation moves to this boundary in #435; guarded removal follows in #436.

Amended 2026-11-19 (audit FS-4): Archive Finalization no longer removes Dummy Plugins. Turning Dummy Plugins off now means CAO creates and removes no plugin, since a Dummy Plugin an earlier run created may be all that loads an Archive it packed. Creation stays at this boundary.

Amended 2026-12-05: Pure Archive Rules, naming, classification, partitioning, and Dummy Plugin bytes moved out of `cao-archive` into the pure-Rust `cao-archive-rules` crate so `cao-core`, `cao-profiles`, and `cao-gui` use them directly without pulling in `ba2` or C++ dependencies. `cao-archive` now focuses solely on `ba2` container I/O, and Archive Finalization still owns Loading Plugin mutations.

Amended 2026-12-30: Archive container I/O over `ba2` folded into crate-private `cao-optimizers::archives` and `cao-archive` was deleted (see [ADR-0009](0009-optimizers-owns-archive-container-io.md)). Archive Finalization still owns Loading Plugin mutations.

Amended 2026-12-30: `cao-archive-rules` dropped directory listing (`list_plugins`, `list_archives`, and the I/O and encoding variants on `ArchiveRulesError`) to remain purely in-process with no filesystem or container I/O, replacing `ArchiveName::make` with `ArchiveName::parse`. Archive Finalization now owns unified single-pass Mod Root scanning for plugins, existing Archives, and case-twin detection, while still owning Loading Plugin mutations.
