# Fixtures for noetl/server#617 (templated loop numerics)

Real playbooks from the `noetl/e2e` repository, commit `9cc5dda7` (main), copied
**byte-for-byte**. Keep them byte-identical to upstream: do not reformat or edit
them here. To refresh, copy the files again from a newer `noetl/e2e` commit and
update the commit id below.

| File here | Source in `noetl/e2e` @ `9cc5dda7` |
|---|---|
| `frame_heartbeat_regression.yaml` | `fixtures/playbooks/batch_execution/frame_heartbeat_regression/frame_heartbeat_regression.yaml` |
| `state_report_synthetic_load.yaml` | `fixtures/playbooks/load_test/state_report_synthetic_load/state_report_synthetic_load.yaml` |
| `state_report_synthetic_load_worker.yaml` | `fixtures/playbooks/load_test/state_report_synthetic_load/state_report_synthetic_load_worker.yaml` |

Used by `tests/e2e_templated_loop_numerics.rs` (see noetl/server#617, PR #628).
