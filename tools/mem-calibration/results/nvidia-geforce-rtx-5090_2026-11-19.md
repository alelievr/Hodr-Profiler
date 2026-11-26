# Memory calibration: NVIDIA GeForce RTX 5090 (2026-11-19)

Driver 621.24, Nsight 2026.4.0.0 (build 39228586) (public-release), GPU Trace: Top-Level Triage / PM 16000 MB/s / shader profiler on / Locked to Base.

**Clocks** (median over accepted actions): GPC 2017.5 MHz (p10 2015.8 / p90 2017.5), VRAM 13788.2 MHz, L2 1815.0 MHz; CUDA context: true; reference capture: GPC lock (p90 of per-action GPC) 2017.6 MHz (median 2010.9, p10 1852.7 under heavy passes), VRAM 13788.2 MHz; matches reference: true.

## Latency per level (Nsight counter, SM cycles)

| access | level | footprint | cycles median [p10, p90] | ns | shader clock cycles | cases | n |
|---|---|---|---|---|---|---|---|
| const_ld | constant | 1 KB-4 KB | (no counter) | 16.4 | 33.0 | 3 | 27 |
| const_ld | constant | 8 KB-64 KB | (no counter) | 49.1 | 99.0 | 4 | 36 |
| global_ld | L1 | 4 KB-112 KB | 27.1 [27.0, 27.4] | 13.4 | 52.0 | 10 | 90 |
| global_ld | L2 | 384 KB-96 MB | 343.3 [342.7, 343.8] | 170.2 | 368.1 | 12 | 108 |
| global_ld | VRAM | 1 MB-256 MB | 755.3 [753.6, 756.8] | 374.4 | 779.7 | 6 | 54 |
| global_ld | VRAM+TLB1 | 512 MB-3 GB | 763.6 [759.3, 766.1] | 378.5 | 788.1 | 4 | 36 |
| global_ld | VRAM span 1 MB→3 GB | | +9.0 cycles (+1.2 %) | | | | |
| global_ld_rw | L1 | 32 KB-32 KB | 27.0 [27.0, 27.1] | 13.4 | 52.0 | 1 | 9 |
| global_ld_rw | L2 | 16 MB-16 MB | 343.4 [343.0, 343.9] | 170.2 | 368.2 | 1 | 9 |
| shared_ld | shared | 4 KB-48 KB | 21.0 [21.0, 21.0] | 10.4 | 28.0 | 3 | 27 |
| tex_fetch | L1 | 4 KB-24 KB | 88.1 [88.0, 88.1] | 43.7 | 96.0 | 4 | 36 |
| tex_fetch | L2 | 1 MB-64 MB | 397.8 [394.9, 402.2] | 197.2 | 405.6 | 4 | 36 |
| tex_fetch | VRAM | 64 MB-256 MB | 819.3 [817.0, 821.9] | 406.3 | 826.8 | 2 | 18 |
| tex_fetch | VRAM span 256 MB→1 GB | | +1.4 cycles (+0.2 %) | | | | |
| tex_linear | L1 | 4 KB-24 KB | 112.1 [112.0, 112.2] | 55.6 | 120.0 | 4 | 36 |
| tex_linear | L2 | 1 MB-64 MB | 421.5 [419.0, 426.2] | 209.0 | 429.5 | 4 | 36 |
| tex_linear | VRAM | 64 MB-256 MB | 843.2 [841.0, 845.6] | 418.0 | 851.2 | 2 | 18 |
| tex_linear | VRAM span 256 MB→1 GB | | +3.3 cycles (+0.4 %) | | | | |
| tex_nearest | L1 | 4 KB-24 KB | 88.1 [88.0, 88.1] | 43.7 | 96.0 | 4 | 36 |
| tex_nearest | L2 | 1 MB-64 MB | 397.5 [394.9, 404.0] | 197.2 | 405.5 | 4 | 36 |
| tex_nearest | VRAM | 64 MB-256 MB | 819.5 [817.4, 820.9] | 406.2 | 827.2 | 2 | 18 |
| tex_nearest | VRAM span 256 MB→1 GB | | +1.5 cycles (+0.2 %) | | | | |

## Latency sweep (plateau curve)

| access | mode | footprint | level | counter cycles [p10, p90] | shader cycles | L1 hit % | L2 hit % (L1TEX reads) | VRAM B/load | n |
|---|---|---|---|---|---|---|---|---|---|
| const_ld | warm | 1 KB | constant | - [-, -] | 33.0 | - | - | - | 9 |
| const_ld | warm | 2 KB | constant | - [-, -] | 33.0 | - | - | - | 9 |
| const_ld | warm | 4 KB | constant | - [-, -] | 33.0 | - | - | - | 9 |
| const_ld | warm | 8 KB | constant | - [-, -] | 98.9 | - | - | - | 9 |
| const_ld | warm | 16 KB | constant | - [-, -] | 99.0 | - | - | - | 9 |
| const_ld | warm | 32 KB | constant | - [-, -] | 99.0 | - | - | - | 9 |
| const_ld | warm | 64 KB | constant | - [-, -] | 99.0 | - | - | - | 9 |
| global_ld | cold | 1 MB | VRAM | 755.9 [755.0, 757.1] | 780.2 | 0.0 | 39.0 | 32.1 | 9 |
| global_ld | cold | 4 MB | VRAM | 755.1 [753.8, 757.7] | 780.2 | 0.1 | 37.6 | 44.6 | 9 |
| global_ld | cold | 16 MB | VRAM | 755.4 [753.7, 756.1] | 779.9 | 0.1 | 37.8 | 32.0 | 9 |
| global_ld | cold | 64 MB | VRAM | 754.3 [753.7, 755.9] | 779.3 | 0.1 | 36.4 | 43.9 | 9 |
| global_ld | cold | 128 MB | VRAM | 755.2 [752.9, 757.3] | 779.1 | 0.1 | 38.3 | 41.8 | 9 |
| global_ld | cold | 256 MB | VRAM | 755.5 [754.1, 756.0] | 780.2 | 0.1 | 37.6 | 36.8 | 9 |
| global_ld | cold | 512 MB | VRAM | 759.7 [757.9, 761.6] | 784.2 | 0.2 | 40.2 | 31.9 | 9 |
| global_ld | cold | 1 GB | VRAM | 763.2 [761.5, 765.6] | 787.3 | 0.1 | 40.1 | 32.0 | 9 |
| global_ld | cold | 2 GB | VRAM | 764.3 [763.0, 765.3] | 788.4 | 0.1 | 40.7 | 33.1 | 9 |
| global_ld | cold | 3 GB | VRAM | 764.9 [764.4, 766.7] | 790.1 | 0.1 | 38.2 | 33.2 | 9 |
| global_ld | warm | 4 KB | L1 | 27.0 [27.0, 27.1] | 52.0 | 100.0 | 0.0 | 0.1 | 9 |
| global_ld | warm | 8 KB | L1 | 27.0 [27.0, 27.1] | 52.0 | 99.9 | 0.0 | 0.0 | 9 |
| global_ld | warm | 16 KB | L1 | 27.0 [27.0, 27.1] | 52.0 | 99.8 | 0.0 | 0.0 | 9 |
| global_ld | warm | 24 KB | L1 | 27.1 [27.0, 27.1] | 52.0 | 99.7 | 0.0 | 0.0 | 9 |
| global_ld | warm | 32 KB | L1 | 27.1 [27.0, 27.1] | 52.0 | 99.6 | 0.0 | 0.0 | 9 |
| global_ld | warm | 48 KB | L1 | 27.1 [27.0, 27.1] | 52.0 | 99.6 | 0.0 | 0.0 | 9 |
| global_ld | warm | 64 KB | L1 | 27.1 [27.1, 27.2] | 52.0 | 99.2 | 0.0 | 0.0 | 9 |
| global_ld | warm | 80 KB | L1 | 27.3 [27.1, 27.4] | 52.0 | 98.9 | 0.0 | 0.3 | 9 |
| global_ld | warm | 96 KB | L1 | 27.4 [27.2, 27.5] | 52.0 | 98.4 | 0.0 | 0.0 | 9 |
| global_ld | warm | 112 KB | L1 | 27.3 [27.2, 27.6] | 52.0 | 98.9 | 0.0 | 0.0 | 9 |
| global_ld | warm | 128 KB | L1/L2 mix | 105.0 [104.5, 105.4] | 128.8 | 72.9 | 100.0 | 0.0 | 9 |
| global_ld | warm | 160 KB | L1/L2 mix | 219.5 [215.1, 221.2] | 242.2 | 36.0 | 100.0 | 0.0 | 9 |
| global_ld | warm | 192 KB | L1/L2 mix | 255.6 [250.5, 257.4] | 278.2 | 25.1 | 100.0 | 0.0 | 9 |
| global_ld | warm | 256 KB | L1/L2 mix | 297.7 [296.3, 301.4] | 319.4 | 13.4 | 100.0 | 0.0 | 9 |
| global_ld | warm | 384 KB | L2 | 343.0 [342.8, 343.2] | 367.9 | 0.1 | 100.0 | 0.0 | 9 |
| global_ld | warm | 512 KB | L2 | 343.4 [343.0, 343.6] | 368.3 | 0.1 | 100.0 | 0.0 | 9 |
| global_ld | warm | 1 MB | L2 | 343.3 [343.0, 343.5] | 368.1 | 0.0 | 100.0 | 0.0 | 9 |
| global_ld | warm | 2 MB | L2 | 343.3 [342.8, 343.4] | 368.1 | 0.1 | 100.0 | 0.0 | 9 |
| global_ld | warm | 4 MB | L2 | 343.3 [342.7, 343.8] | 368.1 | 0.1 | 100.0 | 0.0 | 9 |
| global_ld | warm | 8 MB | L2 | 343.3 [343.0, 343.6] | 368.0 | 0.0 | 100.0 | 0.0 | 9 |
| global_ld | warm | 16 MB | L2 | 343.4 [342.8, 343.8] | 368.2 | 0.1 | 100.0 | 0.0 | 9 |
| global_ld | warm | 32 MB | L2 | 343.0 [342.6, 343.5] | 368.0 | 0.1 | 100.0 | 1.1 | 9 |
| global_ld | warm | 48 MB | L2 | 343.4 [343.0, 343.6] | 368.1 | 0.1 | 100.0 | 0.0 | 9 |
| global_ld | warm | 64 MB | L2 | 343.0 [342.6, 343.3] | 367.9 | 0.1 | 100.0 | 0.0 | 9 |
| global_ld | warm | 80 MB | L2 | 343.3 [342.8, 343.4] | 368.0 | 0.1 | 100.0 | 0.0 | 9 |
| global_ld | warm | 96 MB | L2 | 351.6 [350.9, 351.9] | 376.4 | 0.1 | 100.0 | 0.6 | 9 |
| global_ld | warm | 112 MB | L2/VRAM mix | 400.8 [400.5, 401.7] | 425.8 | 0.1 | 100.0 | 4.5 | 9 |
| global_ld | warm | 128 MB | L2/VRAM mix | 447.1 [442.2, 450.2] | 471.9 | 0.0 | 100.0 | 8.4 | 9 |
| global_ld | warm | 256 MB | L2/VRAM mix | 603.0 [594.5, 605.2] | 627.5 | 0.1 | 96.1 | 20.4 | 9 |
| global_ld_rw | warm | 32 KB | L1 | 27.0 [27.0, 27.1] | 52.0 | 99.6 | 0.0 | 0.0 | 9 |
| global_ld_rw | warm | 16 MB | L2 | 343.4 [343.0, 343.9] | 368.2 | 0.1 | 100.0 | 0.2 | 9 |
| shared_ld | warm | 4 KB | shared | 21.0 [21.0, 21.0] | 28.0 | - | - | - | 9 |
| shared_ld | warm | 16 KB | shared | 21.0 [21.0, 21.0] | 28.0 | - | - | - | 9 |
| shared_ld | warm | 48 KB | shared | 21.0 [21.0, 21.0] | 28.0 | - | - | - | 9 |
| tex_fetch | cold | 64 MB | VRAM | 818.9 [815.6, 819.4] | 826.1 | 0.1 | 12.1 | 65.1 | 9 |
| tex_fetch | cold | 256 MB | VRAM | 820.3 [819.1, 822.2] | 827.9 | 0.0 | 11.9 | 64.1 | 9 |
| tex_fetch | warm | 4 KB | L1 | 88.0 [87.9, 88.1] | 96.0 | 99.9 | 0.0 | 0.0 | 9 |
| tex_fetch | warm | 8 KB | L1 | 88.0 [88.0, 88.1] | 96.0 | 99.9 | 0.0 | 1.2 | 9 |
| tex_fetch | warm | 16 KB | L1 | 88.1 [88.0, 88.1] | 96.0 | 99.8 | 0.0 | 0.0 | 9 |
| tex_fetch | warm | 24 KB | L1 | 88.1 [88.1, 88.2] | 96.0 | 99.4 | 0.0 | 0.0 | 9 |
| tex_fetch | warm | 32 KB | L1 | 102.2 [100.9, 103.5] | 110.0 | 94.4 | 100.0 | 0.0 | 9 |
| tex_fetch | warm | 48 KB | L1/L2 mix | 148.1 [145.2, 151.7] ⚑ | 155.7 | 79.2 | 100.0 | 0.0 | 9 |
| tex_fetch | warm | 64 KB | L1/L2 mix | 190.4 [188.1, 193.3] | 197.2 | 64.9 | 100.0 | 3.6 | 9 |
| tex_fetch | warm | 96 KB | L1/L2 mix | 290.9 [288.7, 297.1] | 295.3 | 31.7 | 100.0 | 0.1 | 9 |
| tex_fetch | warm | 128 KB | L1/L2 mix | 339.0 [335.8, 342.6] | 342.0 | 17.6 | 100.0 | 0.4 | 9 |
| tex_fetch | warm | 192 KB | L1/L2 mix | 293.8 [292.3, 296.2] | 297.1 | 31.2 | 100.0 | 0.0 | 9 |
| tex_fetch | warm | 256 KB | L1/L2 mix | 356.7 [353.1, 360.0] | 352.1 | 13.8 | 100.0 | 0.0 | 9 |
| tex_fetch | warm | 1 MB | L2 | 395.1 [394.8, 395.4] | 403.0 | 0.0 | 100.0 | 2.7 | 9 |
| tex_fetch | warm | 8 MB | L2 | 395.1 [394.9, 395.3] | 403.0 | 0.0 | 100.0 | 0.0 | 9 |
| tex_fetch | warm | 32 MB | L2 | 399.9 [399.9, 400.4] | 407.8 | 0.0 | 100.0 | 0.0 | 9 |
| tex_fetch | warm | 64 MB | L2 | 402.2 [401.6, 402.5] | 410.1 | 0.0 | 100.0 | 0.8 | 9 |
| tex_fetch | warm | 256 MB | VRAM | 821.0 [819.1, 822.1] | 828.4 | 0.1 | 12.3 | 64.0 | 9 |
| tex_linear | cold | 64 MB | VRAM | 841.7 [840.6, 843.3] | 850.1 | 0.1 | 12.5 | 64.1 | 9 |
| tex_linear | cold | 256 MB | VRAM | 845.0 [843.3, 846.0] | 852.5 | 0.1 | 12.0 | 64.0 | 9 |
| tex_linear | warm | 4 KB | L1 | 112.1 [112.0, 112.1] | 120.0 | 99.9 | 0.0 | 0.0 | 9 |
| tex_linear | warm | 8 KB | L1 | 112.0 [112.0, 112.1] | 120.0 | 99.7 | 0.0 | 2.9 | 9 |
| tex_linear | warm | 16 KB | L1 | 112.0 [112.0, 112.2] | 120.0 | 99.6 | 0.0 | 0.0 | 9 |
| tex_linear | warm | 24 KB | L1 | 112.1 [112.1, 112.2] | 120.0 | 99.5 | 0.0 | 0.0 | 9 |
| tex_linear | warm | 32 KB | L1 | 137.2 [134.2, 137.7] | 144.8 | 90.4 | 100.0 | 0.0 | 9 |
| tex_linear | warm | 48 KB | L1/L2 mix | 175.2 [173.2, 176.2] | 182.8 | 78.4 | 100.0 | 0.0 | 9 |
| tex_linear | warm | 64 KB | L1/L2 mix | 225.4 [223.0, 227.8] | 232.2 | 61.3 | 100.0 | 0.2 | 9 |
| tex_linear | warm | 96 KB | L1/L2 mix | 319.5 [317.4, 320.3] | 323.4 | 30.8 | 100.0 | 0.0 | 9 |
| tex_linear | warm | 128 KB | L1/L2 mix | 362.3 [359.7, 364.0] | 363.1 | 17.8 | 100.0 | 0.0 | 9 |
| tex_linear | warm | 192 KB | L1/L2 mix | 322.8 [317.9, 326.2] | 325.1 | 28.7 | 100.0 | 0.0 | 9 |
| tex_linear | warm | 256 KB | L1/L2 mix | 382.2 [374.3, 384.1] | 373.3 | 14.1 | 100.0 | 0.0 | 9 |
| tex_linear | warm | 1 MB | L2 | 419.2 [419.0, 419.5] | 427.1 | 0.0 | 100.0 | 0.9 | 9 |
| tex_linear | warm | 8 MB | L2 | 419.1 [418.8, 419.2] | 426.9 | 0.0 | 100.0 | 1.5 | 9 |
| tex_linear | warm | 32 MB | L2 | 424.0 [423.6, 424.5] | 432.1 | 0.0 | 100.0 | 1.3 | 9 |
| tex_linear | warm | 64 MB | L2 | 426.2 [425.5, 426.7] | 434.1 | 0.0 | 100.0 | 0.2 | 9 |
| tex_linear | warm | 256 MB | VRAM | 844.8 [844.2, 846.0] | 852.6 | 0.1 | 12.4 | 70.5 | 9 |
| tex_nearest | cold | 64 MB | VRAM | 818.5 [817.0, 819.4] | 826.2 | 0.1 | 11.3 | 72.2 | 9 |
| tex_nearest | cold | 256 MB | VRAM | 820.1 [819.5, 821.2] | 828.3 | 0.1 | 11.6 | 63.9 | 9 |
| tex_nearest | warm | 4 KB | L1 | 88.0 [88.0, 88.1] | 96.0 | 99.9 | 0.0 | 0.0 | 9 |
| tex_nearest | warm | 8 KB | L1 | 88.0 [88.0, 88.1] | 96.0 | 99.8 | 0.0 | 0.0 | 9 |
| tex_nearest | warm | 16 KB | L1 | 88.1 [88.1, 88.1] | 96.0 | 99.6 | 0.0 | 0.0 | 9 |
| tex_nearest | warm | 24 KB | L1 | 88.1 [88.1, 88.2] | 96.0 | 99.3 | 0.0 | 1.4 | 9 |
| tex_nearest | warm | 32 KB | L1 | 111.0 [110.1, 112.4] | 118.7 | 91.6 | 100.0 | 0.0 | 9 |
| tex_nearest | warm | 48 KB | L1/L2 mix | 150.6 [149.0, 152.7] | 158.2 | 78.4 | 100.0 | 0.0 | 9 |
| tex_nearest | warm | 64 KB | L1/L2 mix | 201.8 [199.5, 203.1] | 208.5 | 61.4 | 100.0 | 0.0 | 9 |
| tex_nearest | warm | 96 KB | L1/L2 mix | 293.5 [290.4, 295.2] | 298.1 | 31.3 | 100.0 | 0.0 | 9 |
| tex_nearest | warm | 128 KB | L1/L2 mix | 337.8 [334.3, 340.3] | 339.5 | 17.9 | 100.0 | 0.0 | 9 |
| tex_nearest | warm | 192 KB | L1/L2 mix | 296.3 [293.8, 302.4] | 299.5 | 28.9 | 100.0 | 0.0 | 9 |
| tex_nearest | warm | 256 KB | L1/L2 mix | 357.4 [351.8, 362.3] | 350.8 | 13.1 | 100.0 | 0.0 | 9 |
| tex_nearest | warm | 1 MB | L2 | 395.2 [395.2, 395.3] | 403.2 | 0.0 | 100.0 | 0.0 | 9 |
| tex_nearest | warm | 8 MB | L2 | 395.0 [394.8, 395.3] | 402.9 | 0.0 | 100.0 | 0.0 | 9 |
| tex_nearest | warm | 32 MB | L2 | 400.2 [399.9, 400.7] | 408.3 | 0.0 | 100.0 | 0.0 | 9 |
| tex_nearest | warm | 64 MB | L2 | 403.9 [402.9, 404.7] | 411.7 | 0.0 | 100.0 | 1.4 | 9 |
| tex_nearest | warm | 256 MB | VRAM | 820.7 [818.2, 822.5] | 828.9 | 0.0 | 12.0 | 64.0 | 9 |

## Bandwidth references ("full speed while accessed")

| case | level | requested GB/s [p10, p90] | B/clk/SM | main Nsight % of peak | n |
|---|---|---|---|---|---|
| bw_global_128_l1_32K | L1 | 27204.3 [26975.2, 27281.6] | 80.0 | L1TEX LSU Data-Stage Throughput 96.0%, L1TEX Throughput 96.0%, VidL2 Throughput 60.9% | 9 |
| bw_global_128_l2_32M | L2 | 4756.1 [4752.7, 4778.7] | 13.9 | VidL2 Sectors 104.5%, VidL2 Throughput 104.5%, VidL2 Request Active 52.3% | 9 |
| bw_global_128_vram_2G | VRAM | 1359.9 [1343.8, 1363.0] | 4.0 | VRAM Total Bandwidth 75.9%, VRAM Read Bandwidth 75.4%, VidL2 Sectors 29.8% | 9 |
| bw_global_strided_l2_32M | L2 | 343.5 [339.5, 344.9] | 1.0 | VidL2 Request Active 98.5%, VidL2 Throughput 98.5%, VidL2 Sectors 49.2% | 9 |
| bw_global_strided_vram_2G | VRAM | 165.8 [164.7, 166.1] | 0.5 | VRAM Total Bandwidth 75.2%, VRAM Read Bandwidth 75.1%, VidL2 Request Active 47.5% | 9 |
| bw_shared_128 | shared | 43601.1 [43532.8, 43623.5] | 127.2 | L1TEX LSU Data-Stage Throughput 99.3%, L1TEX Throughput 99.3%, L1TEX Shared Memory Bandwidth 99.3% | 9 |
| bw_shared_32_conflict1 | shared | 21866.2 [21562.9, 21887.6] | 63.8 | SM Throughput 56.8%, L1TEX LSU Data-Stage Throughput 49.8%, L1TEX Throughput 49.8% | 9 |
| bw_shared_32_conflict2 | shared | 21833.8 [21624.8, 21854.7] | 63.7 | L1TEX LSU Data-Stage Throughput 99.5%, L1TEX Throughput 99.5%, L1TEX Shared Memory Bandwidth 99.5% | 9 |
| bw_shared_32_conflict32 | shared | 1369.1 [1367.9, 1369.1] | 4.0 | L1TEX LSU Data-Stage Throughput 99.8%, L1TEX Throughput 99.8%, L1TEX Shared Memory Bandwidth 99.8% | 9 |
| bw_shared_32_conflict8 | shared | 5475.9 [5461.6, 5476.6] | 16.0 | L1TEX LSU Data-Stage Throughput 99.6%, L1TEX Throughput 99.6%, L1TEX Shared Memory Bandwidth 99.6% | 9 |
| bw_tex_fetch_rgba32f_l1_16K | L1 | 10949.3 [10948.9, 10949.6] | 31.9 | L1TEX Texture Data-Stage Throughput 99.7%, L1TEX Throughput 99.7%, L1TEX Texture Filter-Stage Throughput 24.9% | 9 |
| bw_tex_fetch_rgba32f_l2_16M | L2 | 5357.3 [5355.1, 5359.1] | 15.7 | VidL2 Throughput 96.1%, VidL2 Sectors 96.1%, L1TEX Throughput 49.0% | 9 |
| bw_tex_fetch_rgba32f_vram_1G | VRAM | 1354.2 [1353.4, 1357.4] | 4.0 | VRAM Total Bandwidth 76.9%, VRAM Read Bandwidth 76.7%, VidL2 Sectors 24.4% | 9 |
| bw_tex_linear_rgba8_l1_16K | L1 | 5425.9 [5402.7, 5434.2] | 15.9 | L1TEX Texture Filter-Stage Throughput 99.0%, L1TEX Throughput 99.0%, L1TEX Texture Data-Stage Throughput 99.0% | 9 |
| bw_tex_linear_rgba8_l2_16M | L2 | 2130.1 [2110.1, 2144.3] | 6.3 | VidL2 Throughput 91.4%, VidL2 Sectors 91.4%, VidL2 Request Active 55.2% | 9 |

## Rejections

0 rejected capture run(s), 0 rejected measurement(s) (details in the JSON). Flagged spread > 3 %: ["lat_tex_fetch_warm_48K"].
