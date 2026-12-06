# Directory aggregation optimization: 2026-12-06

The baseline is commit `2dbd701`. The candidate reuses the existing path and
FRN permutations for `du`, then walks the matching paths once with a directory
stack. Both builds used the same 4,732,579-entry FERIDX snapshot (1,737,085,816
bytes, SHA-256 `52684FB6399859248713CF15AD997D02570C25CDCE43A0E6C41EC59E2C1C2754`).

The table reports the median of three alternating baseline/candidate runs.
Each reported time is itself the median of nine warm runs, each lasting at least
25 ms. The benchmark uses release builds from the local GNU toolchain. Directory
queries use `top=20` and logical-size ordering.

| Root | Depth | Baseline | Candidate | Speedup |
|---|---:|---:|---:|---:|
| `D:\Kita-Tools\Coding\fer` | 0 | 2.54 ms | 1.40 ms | 1.82× |
| `D:\Kita-Tools\Coding\fer` | 1 | 2.38 ms | 1.28 ms | 1.86× |
| `D:\Kita-Tools\Coding\fer` | unlimited | 2.63 ms | 1.62 ms | 1.63× |
| `D:\Kita-Tools\Coding` | 0 | 17.60 ms | 10.32 ms | 1.70× |
| `D:\Kita-Tools\Coding` | 1 | 18.40 ms | 11.60 ms | 1.59× |
| `D:\Kita-Tools\Coding` | unlimited | 19.93 ms | 11.94 ms | 1.67× |
| `D:\` | 0 | 1,184.93 ms | 292.07 ms | 4.06× |
| `D:\` | 1 | 1,173.41 ms | 264.79 ms | 4.43× |
| `D:\` | unlimited | 1,209.85 ms | 385.97 ms | 3.13× |

On the deterministic one-million-entry fixture, `D:\bench` at depth 1 went
from 107.19 ms to 20.52 ms (5.22×). All directory report fingerprints matched
in the real and synthetic runs. Search and sort fingerprints also matched.
The full-volume depth-1 baseline medians ranged from 1,017.78 to 1,510.23 ms;
candidate medians ranged from 263.66 to 336.75 ms. The per-run timings and
fingerprints are in
[search-2026-12-06-round4.json](benchmarks/search-2026-12-06-round4.json).

The implementation takes matching entries directly from the existing
case-insensitive path permutation. Broad subtrees reuse a compact ID bitmap
while scanning the existing FRN permutation to keep the first in-scope hard-link
alias. A path-stack traversal credits each file to its nearest indexed parent,
rolls each directory into its parent once, and adds report totals during the
same pass. This removes the per-call directory hash table and repeated parent
lookups while preserving component boundaries, missing-parent behavior, alias
ownership, depth, top ordering, and overflow rules. The FERIDX layout and API
response fields are unchanged.

During one full-volume `/api/du` request against the same snapshot, the
harness's process peak-memory counter reported 230.8 MiB for the baseline and
30.4 MiB for the candidate. Both reports contained 2,784,847 files and totaled
767,450,114,083 logical bytes. The harness data is in the benchmark JSON.

Validation: 339 tests passed and 16 were ignored; Clippy passed with
`-D warnings`; release CLI, GUI, and benchmark builds succeeded. Nine live API
tests passed. Two independent serve instances produced 336 matching HTTP
responses after removing the elapsed-time field from each response.
