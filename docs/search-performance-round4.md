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
| `D:\Kita-Tools\Coding\fer` | 0 | 2.23 ms | 1.37 ms | 1.63× |
| `D:\Kita-Tools\Coding\fer` | 1 | 2.10 ms | 1.38 ms | 1.51× |
| `D:\Kita-Tools\Coding\fer` | unlimited | 2.23 ms | 1.67 ms | 1.33× |
| `D:\Kita-Tools\Coding` | 0 | 16.17 ms | 11.81 ms | 1.37× |
| `D:\Kita-Tools\Coding` | 1 | 15.70 ms | 11.60 ms | 1.35× |
| `D:\Kita-Tools\Coding` | unlimited | 18.90 ms | 13.34 ms | 1.42× |
| `D:\` | 0 | 980.35 ms | 187.82 ms | 5.22× |
| `D:\` | 1 | 980.50 ms | 188.34 ms | 5.21× |
| `D:\` | unlimited | 1,078.36 ms | 294.74 ms | 3.66× |

On the deterministic one-million-entry fixture, `D:\bench` at depth 1 went
from 107.19 ms to 16.18 ms (6.63×). All directory report fingerprints matched
in the real and synthetic runs. Search and sort fingerprints also matched.
The full-volume depth-1 baseline medians ranged from 974.49 to 1,020.45 ms;
candidate medians ranged from 179.61 to 208.46 ms. The per-run timings and
fingerprints are in
[search-2026-12-06-round4.json](benchmarks/search-2026-12-06-round4.json).

The implementation takes matching entries directly from the existing
case-insensitive path permutation. Broad subtrees mark files in a compact ID
bitmap, then scan the FRN permutation to keep the first in-scope hard-link
alias. This avoids materializing and sorting millions of IDs. Small subtrees
keep a sparse ID list. A path-stack traversal credits each file to its nearest
indexed parent, rolls each directory into its parent once, and adds report
totals during the same pass. The scan removes the per-call directory hash table
and repeated parent lookups while preserving component boundaries,
missing-parent behavior, alias ownership, depth, top ordering, and overflow
rules. The FERIDX layout and API response fields are unchanged.

During one full-volume `/api/du` request against the same snapshot, the
process peak paged-memory counter reported 230.8 MiB for the baseline and
5.87 MiB for the candidate. Both reports contained 2,784,847 files and totaled
767,450,114,083 logical bytes. The harness data is in the benchmark JSON.

Validation: 340 tests passed and 16 were ignored; Clippy passed with
`-D warnings`; release CLI, GUI, and benchmark builds succeeded. Nine live API
tests passed. Two independent serve instances produced 336 matching HTTP
responses after removing the elapsed-time field from each response.
