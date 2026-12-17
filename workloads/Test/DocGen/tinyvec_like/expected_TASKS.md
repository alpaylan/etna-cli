# tinyvec_like — ETNA Tasks

Total tasks: 2

## Task Index

| Task | Variant | Strategy | Property | Witness |
|------|---------|----------|----------|---------|
| 001 | `debug_alternate_empty_a711c72_1` | proptest | `ArrayvecDebugMatchesSlice` | `witness_arrayvec_debug_matches_slice_case_empty` |
| 002 | `swap_remove_last_71ad62a_1` | proptest | `SwapRemoveLastReturnsTail` | `witness_swap_remove_last_returns_tail_case_single` |

## Witness Catalog

- `witness_arrayvec_debug_matches_slice_case_empty` — exposes the stray comma on empty input
- `witness_arrayvec_debug_matches_slice_case_three_elements` — base passes, variant fails
- `witness_swap_remove_last_returns_tail_case_single` — base passes, variant fails
- `witness_swap_remove_last_returns_tail_case_four_elements` — hits the tail-index boundary on a populated vec
