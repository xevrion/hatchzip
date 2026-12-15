# ZIP command benchmark

Use Node 24 or newer with its built-in Zstandard and CRC support. No npm dependencies. In a scratch directory on the target volume, pass an odd trial count and paths to trusted HatchZip CLI binaries built with matching release settings.

```sh
node /path/to/scripts/zip-bench/bench.cjs 9 ./before ./after > trials.jsonl
```

The only inputs are executable paths and the count. Each command receives a generated ZIP in a fresh scratch tree. In-place extraction deletes that ZIP. Successful runs clean their scratch directory. On failure the script prints the path to the remaining test files.

The script warms each build once and rotates which build goes first. Each line gives the workload, size in bytes, executable basenames, medians and all timings in milliseconds. Match each timing array to the binary in the same position. Compare the median of the older build with the median of the newer one for the same command. A ratio above 1 means higher throughput.

- `check` includes process launch, opening, planning and exit.
- `extract` is a separate command including its own plan, Verify First, output, durable commits and exit.
- Fixture generation, input preservation checks and SHA-256 comparisons are outside the timer. Each run checks the names of all output files. The last line confirms that damaged samples were rejected and preserved.
- The workloads are 32 MiB each of Zstandard, stored and Deflate data, 128 small Zstandard files and two 96 MiB sets. ZIP64 cases use a ZIP64 end record with small offsets.
- The inputs can be cached. Both output streams are piped, so the interactive terminal progress display is inactive. These tests measure CLI latency on small ZIPs. They do not measure GUI latency, memory use or disk capacity.

For Windows process I/O, run the optional script in a separate PowerShell 7 session from the same scratch directory.

```powershell
& C:\path\to\scripts\zip-bench\io.ps1 -Programs @('.\before.exe','.\after.exe')
```

The I/O sample runs a 32 MiB Zstandard fixture. Counters cover the whole process, including cached operations. Compare operation counts and bytes separately.

For a short interactive check with stderr attached to a real terminal, run the following command. It reports 21 alternating trials per build on a generated 64 KiB ZIP after one warm-up per build. Redirect only stdout when saving JSON.

```sh
node /path/to/scripts/zip-bench/terminal.cjs ./before ./after
```
