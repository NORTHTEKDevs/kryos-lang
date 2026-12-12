| Benchmark | kryos-llvm | kryos-cranelift | rust -O | clang -O2 | clang++ -O2 | mojo | go | python | kryos-llvm / rust |
|---|---|---|---|---|---|---|---|---|---|
| fib | 0.347s | 2.753s | 0.202s | 0.201s | 0.203s | n/a | 0.404s | 9.672s | 1.72x |
| mandelbrot | 0.334s | 0.353s | 0.310s | 0.311s | 0.327s | n/a | 0.311s | 12.209s | 1.08x |
| nbody | 0.118s | 0.534s | 0.089s | 0.119s | 0.119s | n/a | 0.212s | 27.229s | 1.32x |
| binary_trees | 0.624s | 1.733s | 0.478s | 0.445s | 0.463s | n/a | 0.327s | 1.330s | 1.31x |
| fannkuch | 0.156s | 0.560s | 0.162s | 0.150s | 0.149s | n/a | 0.157s | 3.653s | 0.96x |
| matmul | 0.557s | 0.474s | 0.630s | 0.630s | 0.629s | n/a | 0.526s | 20.404s | 0.88x |
| hashmap | 0.055s | 0.060s | 0.102s | n/a | 0.274s | n/a | 0.085s | 0.336s | 0.54x |
