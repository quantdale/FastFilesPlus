## 1. Reproduce and baseline

- [x] 1.1 Force the extended fallback with disposable paths and injected cross-device status. Interrupt a replacement after its first write and replace a prior sibling before cleanup.
- [x] 1.2 Add a named-stream fixture with an empty primary stream and an unsupported-destination double. Count buffer allocations, bytes checksummed and reread on plain copies and moves around 4 MiB.

## 2. Implement

- [x] 2.1 Stage and verify each replacement under exclusive ownership. Recheck the approved target and preserve the original on abort including read-only metadata.
- [x] 2.2 Inventory, transfer and verify all required streams or fail before source removal. Protect each published destination through the matching source cleanup and report partial results by identity.
- [x] 2.3 Reuse bounded copy buffers and remove measured redundant checksumming only where the proof of successful transfer is unchanged.

## 3. Verify

- [x] 3.1 Extend extended-operation fault tests and file_ops_and_preview_integration. Assert sentinel data, every stream, source survival, staging residue, history and concurrent target replacement.
- [x] 3.2 Compare throughput, CPU, extra I/O and peak handles for many small files and large transfers under identical verification rules.
