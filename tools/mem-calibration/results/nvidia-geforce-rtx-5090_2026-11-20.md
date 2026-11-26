# Memory calibration: NVIDIA GeForce RTX 5090 (2026-11-20)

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

## Bandwidth references ("achievable full speed": best sustained case per unit)

| unit | reference case | variant | requested GB/s | B/clk/SM | GPC dip % (median) |
|---|---|---|---|---|---|
| L1 (global loads) | bw_ld_l1_64K_w4_u8_ro | w4_u8_ro l1_region 40 warps/SM (48 regs) | 43254.8 | 126.2 | 0.1 |
| L2 (global loads) | bw_ld_l2_32M_w2_u8_co | w2_u8_co stream 48 warps/SM (27 regs) | 5443.1 | 15.9 | 0.1 |
| VRAM (global loads) | bw_ld_vram_2G_w4_u8_co | w4_u8_co stream 48 warps/SM (40 regs) | 1362.5 | 4.0 | 0.2 |
| Shared memory | bw_shared_128 |  | 43602.4 | 127.2 | 0.0 |
| Texture fetch L1 | bw_tex_fetch_rgba32f_l1_16K |  | 10948.5 | 31.9 | 0.0 |
| Texture fetch L2 | bw_tex_fetch_rgba32f_l2_16M |  | 5357.3 | 15.6 | 0.1 |
| Texture fetch VRAM | bw_tex_fetch_rgba32f_vram_1G |  | 1351.9 | 3.9 | 0.2 |
| Texture bilinear L1 | bw_tex_linear_rgba8_l1_16K |  | 5433.0 | 15.9 | 0.3 |

### Compared with the previous result (nvidia-geforce-rtx-5090_2026-11-19.json) and published numbers

| unit | previous case | previous GB/s | previous B/clk/SM | new GB/s | new B/clk/SM | change |
|---|---|---|---|---|---|---|
| L1 (global loads) | bw_global_128_l1_32K | 27204.3 | 80.0 | 43254.8 | 126.2 | +59.0 % |
| L2 (global loads) | bw_global_128_l2_32M | 4756.1 | 13.9 | 5443.1 | 15.9 | +14.4 % |
| VRAM (global loads) | bw_global_128_vram_2G | 1359.9 | 4.0 | 1362.5 | 4.0 | +0.2 % |
| Shared memory | bw_shared_128 | 43601.1 | 127.2 | 43602.4 | 127.2 | +0.0 % |
| Texture fetch L1 | bw_tex_fetch_rgba32f_l1_16K | 10949.3 | 31.9 | 10948.5 | 31.9 | -0.0 % |
| Texture fetch L2 | bw_tex_fetch_rgba32f_l2_16M | 5357.3 | 15.7 | 5357.3 | 15.6 | +0.0 % |
| Texture fetch VRAM | bw_tex_fetch_rgba32f_vram_1G | 1354.2 | 4.0 | 1351.9 | 3.9 | -0.2 % |
| Texture bilinear L1 | bw_tex_linear_rgba8_l1_16K | 5425.9 | 15.9 | 5433.0 | 15.9 | +0.1 % |

Published (per clock): L1 (global loads) 117.6 B/clk/SM (Chips and Cheese, RTX PRO 6000 Blackwell (GB202, same die); global loads; 126 B/clk/SM for a mixed load test); Shared memory 127.0 B/clk/SM (Chips and Cheese, RTX PRO 6000 Blackwell (GB202, same die)); Texture bilinear L1 4.0 texels/clk/SM (Chips and Cheese, RTX PRO 6000 Blackwell (GB202, same die)); latency (arXiv 2507.10789 (RTX 5080, GB203); L2 ~358-365 cycles, shared ~21-28 cycles: matches this calibration's latency).

## Bandwidth cases

| case | level | variant | requested GB/s [p10, p90] | B/clk/SM | GPC dip % | main Nsight % of peak | issue % | LG data % | warps/SM | n |
|---|---|---|---|---|---|---|---|---|---|---|
| bw_global_128_l1_32K | L1 (excluded) |  | 27046.7 [26815.5, 27398.2] | 79.8 | 1.3 | L1TEX LSU Data-Stage Throughput 95.8%, L1TEX Throughput 95.8%, L1TEX Local+Global Data-Stage Throughput 77.3% | 41.2 | 77.3 | 31.9 | 9 |
| bw_global_128_l2_32M | L2 (excluded) |  | 4762.5 [4758.3, 4790.9] | 13.9 | 0.1 | VidL2 Sectors 104.6%, VidL2 Throughput 104.6%, VidL2 Request Active 52.3% | 7.4 | 14.5 | 46.0 | 9 |
| bw_global_128_vram_2G | VRAM (excluded) |  | 1361.0 [1343.2, 1364.2] | 4.0 | 0.1 | VRAM Total Bandwidth 76.0%, VRAM Read Bandwidth 75.4%, VidL2 Sectors 29.8% | 2.1 | 3.9 | 44.7 | 9 |
| bw_global_strided_l2_32M | L2 |  | 343.3 [339.8, 345.2] | 1.0 | 0.0 | VidL2 Request Active 98.4%, VidL2 Throughput 98.4%, VidL2 Sectors 49.2% | 1.1 | 25.0 | 31.6 | 9 |
| bw_global_strided_vram_2G | VRAM (excluded) |  | 164.9 [162.5, 166.2] | 0.5 | 0.1 | VRAM Total Bandwidth 75.4%, VRAM Read Bandwidth 74.2%, VidL2 Request Active 47.3% | 0.6 | 12.0 | 35.1 | 9 |
| bw_shared_128 | shared |  | 43602.4 [43215.8, 43630.5] | 127.2 | 0.0 | L1TEX LSU Data-Stage Throughput 99.2%, L1TEX Throughput 99.2%, L1TEX Shared Memory Bandwidth 99.2% | 27.2 | 0.0 | 21.4 | 9 |
| bw_shared_32_conflict1 | shared |  | 21853.4 [21529.1, 21877.6] | 63.8 | 0.1 | SM Throughput 56.8%, L1TEX LSU Data-Stage Throughput 49.8%, L1TEX Throughput 49.8% | 42.4 | 0.0 | 27.0 | 9 |
| bw_shared_32_conflict2 | shared |  | 21839.5 [21771.4, 21854.6] | 63.7 | 0.1 | L1TEX LSU Data-Stage Throughput 99.5%, L1TEX Throughput 99.5%, L1TEX Shared Memory Bandwidth 99.5% | 42.4 | 0.0 | 27.0 | 9 |
| bw_shared_32_conflict32 | shared |  | 1369.1 [1366.9, 1369.2] | 4.0 | 0.0 | L1TEX LSU Data-Stage Throughput 99.7%, L1TEX Throughput 99.7%, L1TEX Shared Memory Bandwidth 99.7% | 2.7 | 0.0 | 27.0 | 9 |
| bw_shared_32_conflict8 | shared |  | 5475.9 [5467.9, 5476.3] | 16.0 | 0.0 | L1TEX LSU Data-Stage Throughput 99.7%, L1TEX Throughput 99.7%, L1TEX Shared Memory Bandwidth 99.7% | 10.7 | 0.0 | 26.9 | 9 |
| bw_tex_fetch_rgba32f_l1_16K | L1 |  | 10948.5 [10895.1, 10949.9] | 31.9 | 0.0 | L1TEX Texture Data-Stage Throughput 99.6%, L1TEX Throughput 99.6%, L1TEX Texture Filter-Stage Throughput 24.9% | 14.2 | 0.0 | 47.8 | 9 |
| bw_tex_fetch_rgba32f_l2_16M | L2 |  | 5357.3 [5353.5, 5359.0] | 15.6 | 0.1 | VidL2 Throughput 96.1%, VidL2 Sectors 96.1%, L1TEX Throughput 48.9% | 7.0 | 0.0 | 46.4 | 9 |
| bw_tex_fetch_rgba32f_vram_1G | VRAM |  | 1351.9 [1349.7, 1355.6] | 3.9 | 0.2 | VRAM Total Bandwidth 76.8%, VRAM Read Bandwidth 76.6%, VidL2 Throughput 24.3% | 1.8 | 0.0 | 46.0 | 9 |
| bw_tex_linear_rgba8_l1_16K | L1 |  | 5433.0 [5406.9, 5442.6] | 15.9 | 0.3 | L1TEX Texture Filter-Stage Throughput 99.2%, L1TEX Throughput 99.2%, L1TEX Texture Data-Stage Throughput 99.2% | 46.9 | 0.0 | 36.5 | 9 |
| bw_tex_linear_rgba8_l2_16M | L2 |  | 2159.3 [2134.6, 2170.5] | 6.4 | 0.9 | VidL2 Throughput 91.6%, VidL2 Sectors 91.6%, VidL2 Request Active 55.3% | 18.8 | 0.0 | 36.8 | 9 |
| bw_ld_l1_16K_w2_u8_ro | L1 (excluded) | w2_u8_ro l1_region 48 warps/SM (40 regs) | 40561.7 [40270.1, 40675.2] | 118.8 | 0.6 | L1TEX LSU Data-Stage Throughput 95.8%, L1TEX Throughput 95.8%, L1TEX Local+Global Data-Stage Throughput 92.8% | 64.9 | 92.8 | 32.8 | 9 |
| bw_ld_l1_16K_w4_u4_ro | L1 (excluded) | w4_u4_ro l1_region 40 warps/SM (48 regs) | 38763.6 [38458.4, 38886.9] | 113.3 | 0.2 | L1TEX LSU Data-Stage Throughput 99.5%, L1TEX Throughput 99.5%, L1TEX Local+Global Data-Stage Throughput 88.4% | 42.2 | 88.4 | 27.6 | 9 |
| bw_ld_l1_32K_w1_u16_ro | L1 | w1_u16_ro l1_region 48 warps/SM (25 regs) | 21901.5 [21760.2, 21904.0] | 63.9 | 0.0 | L1TEX Throughput 49.8%, L1TEX LSU Data-Stage Throughput 49.8%, L1TEX Local+Global Data-Stage Throughput 49.8% | 48.3 | 49.8 | 28.4 | 9 |
| bw_ld_l1_32K_w1_u4_ro | L1 | w1_u4_ro l1_region 48 warps/SM (40 regs) | 21655.0 [21621.2, 21847.0] | 63.4 | 0.3 | SM Issue Stage Throughput 53.8%, SM Throughput 53.8%, L1TEX Throughput 49.5% | 53.8 | 49.5 | 30.7 | 9 |
| bw_ld_l1_32K_w1_u8_ro | L1 | w1_u8_ro l1_region 48 warps/SM (40 regs) | 21708.8 [21598.3, 21783.0] | 63.3 | 0.0 | L1TEX LSU Data-Stage Throughput 49.4%, L1TEX Throughput 49.4%, L1TEX Local+Global Data-Stage Throughput 49.4% | 49.1 | 49.4 | 30.2 | 9 |
| bw_ld_l1_32K_w2_u16_ro | L1 | w2_u16_ro l1_region 48 warps/SM (40 regs) | 42679.9 [42653.6, 42728.2] | 125.2 | 0.6 | L1TEX LSU Data-Stage Throughput 97.8%, L1TEX Throughput 97.8%, L1TEX Local+Global Data-Stage Throughput 97.8% | 65.7 | 97.8 | 32.5 | 9 |
| bw_ld_l1_32K_w2_u4_ro | L1 | w2_u4_ro l1_region 48 warps/SM (40 regs) | 41524.5 [41349.6, 41895.8] | 122.6 | 1.0 | L1TEX LSU Data-Stage Throughput 95.8%, L1TEX Throughput 95.8%, L1TEX Local+Global Data-Stage Throughput 95.8% | 71.1 | 95.8 | 32.2 | 9 |
| bw_ld_l1_32K_w2_u8_nt | L1 (excluded) | w2_u8_nt l1_region 48 warps/SM (40 regs) | 40490.6 [40364.2, 40664.6] | 118.8 | 0.6 | L1TEX LSU Data-Stage Throughput 95.7%, L1TEX Throughput 95.7%, L1TEX Local+Global Data-Stage Throughput 92.8% | 64.9 | 92.8 | 32.8 | 9 |
| bw_ld_l1_32K_w2_u8_ro | L1 (excluded) | w2_u8_ro l1_region 48 warps/SM (40 regs) | 40461.1 [40276.9, 40612.5] | 118.8 | 0.7 | L1TEX LSU Data-Stage Throughput 95.7%, L1TEX Throughput 95.7%, L1TEX Local+Global Data-Stage Throughput 92.8% | 64.9 | 92.8 | 32.8 | 9 |
| bw_ld_l1_32K_w2_u8_ro_16warps | L1 (excluded) | w2_u8_ro l1_region 16 warps/SM (40 regs) | 40008.0 [39866.9, 40200.2] | 117.3 | 0.6 | L1TEX LSU Data-Stage Throughput 94.5%, L1TEX Throughput 94.5%, L1TEX Local+Global Data-Stage Throughput 91.6% | 64.1 | 91.6 | 14.3 | 9 |
| bw_ld_l1_32K_w2_u8_rr | L1 (excluded) | w2_u8_rr l1_region 48 warps/SM (40 regs) | 40350.0 [40238.4, 40592.2] | 118.7 | 0.8 | L1TEX LSU Data-Stage Throughput 95.6%, L1TEX Throughput 95.6%, L1TEX Local+Global Data-Stage Throughput 92.7% | 64.8 | 92.7 | 32.8 | 9 |
| bw_ld_l1_32K_w2_u8_rw | L1 (excluded) | w2_u8_rw l1_region 48 warps/SM (40 regs) | 40572.6 [40324.0, 40650.1] | 119.0 | 0.6 | L1TEX LSU Data-Stage Throughput 95.8%, L1TEX Throughput 95.8%, L1TEX Local+Global Data-Stage Throughput 92.9% | 65.0 | 92.9 | 32.9 | 9 |
| bw_ld_l1_32K_w4_u4_nt | L1 (excluded) | w4_u4_nt l1_region 40 warps/SM (48 regs) | 38868.6 [38558.3, 38879.8] | 113.4 | 0.1 | L1TEX LSU Data-Stage Throughput 99.6%, L1TEX Throughput 99.6%, L1TEX Local+Global Data-Stage Throughput 88.5% | 42.2 | 88.5 | 27.7 | 9 |
| bw_ld_l1_32K_w4_u4_ro | L1 (excluded) | w4_u4_ro l1_region 40 warps/SM (48 regs) | 38796.2 [38484.2, 38878.1] | 113.3 | 0.1 | L1TEX LSU Data-Stage Throughput 99.5%, L1TEX Throughput 99.5%, L1TEX Local+Global Data-Stage Throughput 88.5% | 42.2 | 88.5 | 27.7 | 9 |
| bw_ld_l1_32K_w4_u4_rr | L1 (excluded) | w4_u4_rr l1_region 40 warps/SM (48 regs) | 38772.6 [38453.3, 38863.2] | 113.2 | 0.2 | L1TEX LSU Data-Stage Throughput 99.4%, L1TEX Throughput 99.4%, L1TEX Local+Global Data-Stage Throughput 88.4% | 42.1 | 88.4 | 27.6 | 9 |
| bw_ld_l1_32K_w4_u8_co | L2 | w4_u8_co l1_region 48 warps/SM (40 regs) | 3710.3 [3710.0, 3710.6] | 10.8 | 0.0 | VidL2 Sectors 66.5%, VidL2 Throughput 66.5%, L1TEX Throughput 33.8% | 4.6 | 8.4 | 46.7 | 9 |
| bw_ld_l1_32K_w4_u8_nt | L1 | w4_u8_nt l1_region 40 warps/SM (48 regs) | 42979.3 [42914.2, 43348.6] | 125.9 | 0.1 | L1TEX Throughput 98.3%, L1TEX LSU Data-Stage Throughput 98.3%, L1TEX Local+Global Data-Stage Throughput 98.3% | 46.9 | 98.3 | 25.9 | 9 |
| bw_ld_l1_32K_w4_u8_ro | L1 | w4_u8_ro l1_region 40 warps/SM (48 regs) | 42935.8 [42891.8, 43340.3] | 125.3 | 0.1 | L1TEX Throughput 97.9%, L1TEX LSU Data-Stage Throughput 97.9%, L1TEX Local+Global Data-Stage Throughput 97.9% | 46.6 | 97.9 | 25.8 | 9 |
| bw_ld_l1_32K_w4_u8_ro_16warps | L1 | w4_u8_ro l1_region 16 warps/SM (48 regs) | 42859.8 [42141.5, 43058.9] | 125.1 | 0.1 | L1TEX Throughput 97.7%, L1TEX LSU Data-Stage Throughput 97.7%, L1TEX Local+Global Data-Stage Throughput 97.7% | 46.6 | 97.7 | 13.6 | 9 |
| bw_ld_l1_32K_w4_u8_ro_24warps | L1 | w4_u8_ro l1_region 24 warps/SM (48 regs) | 42956.6 [42374.7, 43177.7] | 125.4 | 0.1 | L1TEX Throughput 97.9%, L1TEX LSU Data-Stage Throughput 97.9%, L1TEX Local+Global Data-Stage Throughput 97.9% | 46.7 | 97.9 | 17.7 | 9 |
| bw_ld_l1_32K_w4_u8_ro_8warps | L1 | w4_u8_ro l1_region 8 warps/SM (48 regs) | 38088.8 [38000.5, 38154.8] | 111.1 | 0.1 | L1TEX Throughput 86.8%, L1TEX LSU Data-Stage Throughput 86.8%, L1TEX Local+Global Data-Stage Throughput 86.8% | 41.4 | 86.8 | 7.2 | 9 |
| bw_ld_l1_32K_w4_u8_rr | L1 | w4_u8_rr l1_region 40 warps/SM (48 regs) | 42945.2 [42794.2, 43330.1] | 125.7 | 0.1 | L1TEX Throughput 98.2%, L1TEX LSU Data-Stage Throughput 98.2%, L1TEX Local+Global Data-Stage Throughput 98.1% | 46.8 | 98.1 | 25.9 | 9 |
| bw_ld_l1_32K_w4_u8_rw | L1 | w4_u8_rw l1_region 40 warps/SM (48 regs) | 42893.4 [42623.1, 43256.7] | 125.5 | 0.3 | L1TEX Throughput 98.0%, L1TEX LSU Data-Stage Throughput 98.0%, L1TEX Local+Global Data-Stage Throughput 98.0% | 46.7 | 98.0 | 25.9 | 9 |
| bw_ld_l1_64K_w2_u8_ro | L1 (excluded) | w2_u8_ro l1_region 48 warps/SM (40 regs) | 40314.9 [39846.3, 40544.6] | 118.5 | 0.8 | L1TEX LSU Data-Stage Throughput 95.4%, L1TEX Throughput 95.4%, L1TEX Local+Global Data-Stage Throughput 92.5% | 64.7 | 92.5 | 32.8 | 9 |
| bw_ld_l1_64K_w4_u16_ro | L1 (excluded) | w4_u16_ro l1_region 40 warps/SM (48 regs) | 39901.1 [39787.3, 39949.0] | 116.5 | 0.1 | L1TEX LSU Data-Stage Throughput 99.4%, L1TEX Throughput 99.4%, L1TEX Local+Global Data-Stage Throughput 90.9% | 43.3 | 90.9 | 26.6 | 9 |
| bw_ld_l1_64K_w4_u4_ro | L1 (excluded) | w4_u4_ro l1_region 40 warps/SM (48 regs) | 38768.1 [38434.3, 38815.6] | 113.2 | 0.1 | L1TEX LSU Data-Stage Throughput 99.4%, L1TEX Throughput 99.4%, L1TEX Local+Global Data-Stage Throughput 88.3% | 42.1 | 88.3 | 27.7 | 9 |
| bw_ld_l1_64K_w4_u8_ro | L1 | w4_u8_ro l1_region 40 warps/SM (48 regs) | 43254.8 [42835.3, 43325.3] | 126.2 | 0.1 | L1TEX Throughput 98.6%, L1TEX LSU Data-Stage Throughput 98.6%, L1TEX Local+Global Data-Stage Throughput 98.6% | 47.0 | 98.6 | 26.1 | 9 |
| bw_ld_l2_32M_w1_u16_ro | L2 | w1_u16_ro stream 48 warps/SM (25 regs) | 5428.4 [5426.6, 5429.4] | 15.8 | 0.1 | VidL2 Throughput 97.2%, VidL2 Sectors 97.2%, L1TEX Throughput 49.5% | 12.0 | 12.4 | 39.2 | 9 |
| bw_ld_l2_32M_w1_u4_ro | L2 | w1_u4_ro stream 48 warps/SM (40 regs) | 5412.0 [5406.5, 5419.9] | 15.8 | 0.1 | VidL2 Throughput 96.9%, VidL2 Sectors 96.9%, L1TEX Throughput 49.3% | 13.4 | 12.3 | 37.8 | 9 |
| bw_ld_l2_32M_w1_u8_ro | L2 | w1_u8_ro stream 48 warps/SM (40 regs) | 5422.0 [5419.2, 5424.4] | 15.8 | 0.1 | VidL2 Throughput 97.1%, VidL2 Sectors 97.1%, L1TEX Throughput 49.4% | 12.3 | 12.3 | 37.8 | 9 |
| bw_ld_l2_32M_w2_u16_ro | L2 | w2_u16_ro stream 48 warps/SM (40 regs) | 5426.0 [5418.2, 5434.2] | 15.8 | 0.1 | VidL2 Throughput 97.3%, VidL2 Sectors 97.2%, L1TEX Throughput 49.5% | 8.3 | 12.4 | 46.3 | 9 |
| bw_ld_l2_32M_w2_u4_ro | L2 | w2_u4_ro stream 48 warps/SM (40 regs) | 5437.6 [5436.4, 5437.8] | 15.9 | 0.0 | VidL2 Throughput 97.4%, VidL2 Sectors 97.4%, L1TEX Throughput 49.5% | 9.2 | 12.4 | 46.4 | 9 |
| bw_ld_l2_32M_w2_u8_co | L2 | w2_u8_co stream 48 warps/SM (27 regs) | 5443.1 [5441.7, 5443.6] | 15.9 | 0.1 | VidL2 Throughput 97.5%, VidL2 Sectors 97.5%, L1TEX Throughput 49.6% | 10.5 | 12.4 | 46.5 | 9 |
| bw_ld_l2_32M_w2_u8_ro | L2 (excluded) | w2_u8_ro stream 48 warps/SM (40 regs) | 5439.0 [5438.4, 5439.8] | 15.9 | 0.1 | VidL2 Throughput 97.5%, VidL2 Sectors 97.5%, L1TEX Throughput 49.6% | 8.7 | 12.4 | 46.1 | 9 |
| bw_ld_l2_32M_w2_u8_rr | L2 (excluded) | w2_u8_rr stream 48 warps/SM (40 regs) | 5439.1 [5434.4, 5439.9] | 15.9 | 0.1 | VidL2 Throughput 97.4%, VidL2 Sectors 97.4%, L1TEX Throughput 49.5% | 8.7 | 12.4 | 46.1 | 9 |
| bw_ld_l2_32M_w4_u16_ro | L2 (excluded) | w4_u16_ro stream 40 warps/SM (48 regs) | 5420.4 [5415.4, 5423.2] | 15.8 | 0.1 | VidL2 Throughput 97.1%, VidL2 Sectors 97.1%, L1TEX Throughput 49.4% | 5.9 | 12.3 | 38.5 | 9 |
| bw_ld_l2_32M_w4_u16_ro_16warps | L2 (excluded) | w4_u16_ro stream 16 warps/SM (48 regs) | 5424.9 [5419.8, 5429.4] | 15.8 | 0.1 | VidL2 Throughput 97.3%, VidL2 Sectors 97.3%, L1TEX Throughput 49.4% | 5.9 | 12.4 | 15.6 | 9 |
| bw_ld_l2_32M_w4_u4_co | L2 (excluded) | w4_u4_co stream 48 warps/SM (40 regs) | 5437.0 [5435.2, 5437.9] | 15.9 | 0.1 | VidL2 Throughput 97.5%, VidL2 Sectors 97.5%, L1TEX Throughput 49.6% | 7.1 | 12.4 | 46.3 | 9 |
| bw_ld_l2_32M_w4_u4_nt | L2 (excluded) | w4_u4_nt stream 40 warps/SM (48 regs) | 5434.1 [5432.4, 5434.9] | 15.9 | 0.1 | VidL2 Throughput 97.4%, VidL2 Sectors 97.4%, L1TEX Throughput 49.5% | 5.9 | 12.4 | 38.6 | 9 |
| bw_ld_l2_32M_w4_u4_ro | L2 (excluded) | w4_u4_ro stream 40 warps/SM (48 regs) | 5433.7 [5431.2, 5435.1] | 15.9 | 0.2 | VidL2 Throughput 97.4%, VidL2 Sectors 97.4%, L1TEX Throughput 49.5% | 5.9 | 12.4 | 38.6 | 9 |
| bw_ld_l2_32M_w4_u4_rr | L2 (excluded) | w4_u4_rr stream 40 warps/SM (48 regs) | 5434.1 [5430.1, 5435.1] | 15.8 | 0.0 | VidL2 Throughput 97.4%, VidL2 Sectors 97.4%, L1TEX Throughput 49.5% | 5.9 | 12.4 | 38.6 | 9 |
| bw_ld_l2_32M_w4_u8_co | L2 | w4_u8_co stream 48 warps/SM (40 regs) | 5438.1 [5436.9, 5438.5] | 15.9 | 0.1 | VidL2 Throughput 97.4%, VidL2 Sectors 97.4%, L1TEX Throughput 49.5% | 6.8 | 12.4 | 46.5 | 9 |
| bw_ld_l2_32M_w4_u8_nt | L2 | w4_u8_nt stream 40 warps/SM (48 regs) | 5438.4 [5437.1, 5439.6] | 15.9 | 0.1 | VidL2 Throughput 97.4%, VidL2 Sectors 97.4%, L1TEX Throughput 49.5% | 5.9 | 12.4 | 36.4 | 9 |
| bw_ld_l2_32M_w4_u8_ro | L2 | w4_u8_ro stream 40 warps/SM (48 regs) | 5438.1 [5437.0, 5439.8] | 15.9 | 0.1 | VidL2 Throughput 97.4%, VidL2 Sectors 97.4%, L1TEX Throughput 49.5% | 5.9 | 12.4 | 36.4 | 9 |
| bw_ld_l2_32M_w4_u8_ro_16warps | L2 | w4_u8_ro stream 16 warps/SM (48 regs) | 5433.0 [5430.6, 5438.2] | 15.8 | 0.0 | VidL2 Throughput 97.4%, VidL2 Sectors 97.4%, L1TEX Throughput 49.5% | 5.9 | 12.4 | 15.5 | 9 |
| bw_ld_l2_32M_w4_u8_ro_24warps | L2 | w4_u8_ro stream 24 warps/SM (48 regs) | 5438.4 [5435.4, 5439.5] | 15.9 | 0.1 | VidL2 Throughput 97.4%, VidL2 Sectors 97.4%, L1TEX Throughput 49.5% | 5.9 | 12.4 | 23.2 | 9 |
| bw_ld_l2_32M_w4_u8_rr | L2 | w4_u8_rr stream 40 warps/SM (48 regs) | 5438.1 [5436.5, 5439.8] | 15.9 | 0.1 | VidL2 Throughput 97.5%, VidL2 Sectors 97.4%, L1TEX Throughput 49.5% | 5.9 | 12.4 | 36.3 | 9 |
| bw_ld_l2_32M_w4_u8_rw | L2 | w4_u8_rw stream 40 warps/SM (48 regs) | 5438.8 [5436.6, 5439.9] | 15.9 | 0.1 | VidL2 Sectors 97.5%, VidL2 Throughput 97.5%, L1TEX Throughput 49.6% | 5.9 | 12.4 | 36.4 | 9 |
| bw_ld_l2_57800K_w4_u4_ro_gridstride | L2 (excluded) | w4_u4_ro gridstride 40 warps/SM (48 regs) | 5228.9 [5227.0, 5234.6] | 15.3 | 0.1 | VidL2 Throughput 92.4%, VidL2 Sectors 92.4%, L1TEX Throughput 47.0% | 6.2 | 11.9 | 35.9 | 9 |
| bw_ld_l2_64M_w4_u8_ro | L2 | w4_u8_ro stream 40 warps/SM (48 regs) | 5441.8 [5440.4, 5443.3] | 15.9 | 0.1 | VidL2 Throughput 97.5%, VidL2 Sectors 97.5%, L1TEX Throughput 49.6% | 5.9 | 12.4 | 36.2 | 9 |
| bw_ld_l2_71400K_w4_u8_ro_gridstride | L2 | w4_u8_ro gridstride 40 warps/SM (48 regs) | 5288.6 [5259.5, 5295.4] | 15.4 | 0.1 | VidL2 Throughput 93.6%, VidL2 Sectors 93.6%, L1TEX Throughput 47.6% | 5.9 | 12.0 | 36.4 | 9 |
| bw_ld_l2_8M_w4_u8_ro | L2 | w4_u8_ro stream 40 warps/SM (48 regs) | 5335.9 [5319.9, 5349.7] | 15.6 | 0.1 | VidL2 Throughput 95.4%, VidL2 Sectors 95.4%, L1TEX Throughput 48.5% | 5.8 | 12.2 | 36.3 | 9 |
| bw_ld_vram_2094400K_w4_u4_ro_gridstride | VRAM (excluded) | w4_u4_ro gridstride 40 warps/SM (48 regs) | 1354.7 [1351.7, 1356.5] | 4.0 | 0.1 | VRAM Total Bandwidth 76.7%, VRAM Read Bandwidth 76.7%, VidL2 Throughput 24.3% | 1.6 | 3.1 | 38.0 | 9 |
| bw_ld_vram_2094400K_w4_u8_ro_gridstride | VRAM | w4_u8_ro gridstride 40 warps/SM (48 regs) | 1355.9 [1354.1, 1357.1] | 4.0 | 0.1 | VRAM Total Bandwidth 76.8%, VRAM Read Bandwidth 76.8%, VidL2 Throughput 24.3% | 1.5 | 3.1 | 38.0 | 9 |
| bw_ld_vram_2G_w1_u16_ro | VRAM | w1_u16_ro stream 48 warps/SM (25 regs) | 1351.2 [1349.6, 1352.7] | 3.9 | 0.1 | VRAM Total Bandwidth 76.5%, VRAM Read Bandwidth 76.5%, VidL2 Throughput 24.2% | 3.0 | 3.1 | 38.2 | 9 |
| bw_ld_vram_2G_w1_u8_ro | VRAM | w1_u8_ro stream 48 warps/SM (40 regs) | 1356.7 [1355.3, 1358.5] | 4.0 | 0.1 | VRAM Total Bandwidth 76.8%, VRAM Read Bandwidth 76.8%, VidL2 Throughput 24.3% | 3.1 | 3.1 | 36.1 | 9 |
| bw_ld_vram_2G_w2_u8_ro | VRAM (excluded) | w2_u8_ro stream 48 warps/SM (40 regs) | 1352.3 [1351.1, 1355.7] | 3.9 | 0.1 | VRAM Total Bandwidth 76.6%, VRAM Read Bandwidth 76.6%, VidL2 Throughput 24.3% | 2.2 | 3.1 | 45.1 | 9 |
| bw_ld_vram_2G_w4_u16_ro | VRAM (excluded) | w4_u16_ro stream 40 warps/SM (48 regs) | 1353.0 [1348.6, 1354.2] | 3.9 | 0.0 | VRAM Total Bandwidth 76.6%, VRAM Read Bandwidth 76.6%, VidL2 Throughput 24.3% | 1.5 | 3.1 | 38.3 | 9 |
| bw_ld_vram_2G_w4_u16_ro_16warps | VRAM (excluded) | w4_u16_ro stream 16 warps/SM (48 regs) | 1357.6 [1353.6, 1358.5] | 4.0 | 0.0 | VRAM Total Bandwidth 76.9%, VRAM Read Bandwidth 76.9%, VidL2 Throughput 24.3% | 1.5 | 3.1 | 15.4 | 9 |
| bw_ld_vram_2G_w4_u4_co | VRAM (excluded) | w4_u4_co stream 48 warps/SM (40 regs) | 1347.8 [1345.5, 1350.4] | 3.9 | 0.0 | VRAM Total Bandwidth 76.3%, VRAM Read Bandwidth 76.3%, VidL2 Throughput 24.2% | 1.8 | 3.1 | 45.5 | 9 |
| bw_ld_vram_2G_w4_u4_nt | VRAM (excluded) | w4_u4_nt stream 40 warps/SM (48 regs) | 1354.3 [1353.8, 1355.7] | 4.0 | 0.0 | VRAM Total Bandwidth 76.7%, VRAM Read Bandwidth 76.7%, VidL2 Throughput 24.3% | 1.5 | 3.1 | 38.3 | 9 |
| bw_ld_vram_2G_w4_u4_ro | VRAM (excluded) | w4_u4_ro stream 40 warps/SM (48 regs) | 1353.3 [1352.1, 1355.9] | 3.9 | 0.0 | VRAM Total Bandwidth 76.7%, VRAM Read Bandwidth 76.7%, VidL2 Throughput 24.3% | 1.5 | 3.1 | 38.3 | 9 |
| bw_ld_vram_2G_w4_u8_co | VRAM | w4_u8_co stream 48 warps/SM (40 regs) | 1362.5 [1355.3, 1362.8] | 4.0 | 0.2 | VRAM Total Bandwidth 77.1%, VRAM Read Bandwidth 77.1%, VidL2 Throughput 24.4% | 1.7 | 3.1 | 46.4 | 9 |
| bw_ld_vram_2G_w4_u8_nt | VRAM | w4_u8_nt stream 40 warps/SM (48 regs) | 1355.5 [1351.2, 1357.8] | 4.0 | 0.0 | VRAM Total Bandwidth 76.8%, VRAM Read Bandwidth 76.8%, VidL2 Throughput 24.3% | 1.5 | 3.1 | 37.0 | 9 |
| bw_ld_vram_2G_w4_u8_ro | VRAM | w4_u8_ro stream 40 warps/SM (48 regs) | 1353.5 [1351.7, 1356.4] | 4.0 | 0.0 | VRAM Total Bandwidth 76.7%, VRAM Read Bandwidth 76.7%, VidL2 Throughput 24.3% | 1.5 | 3.1 | 37.0 | 9 |
| bw_ld_vram_2G_w4_u8_ro_16warps | VRAM | w4_u8_ro stream 16 warps/SM (48 regs) | 1361.8 [1359.4, 1362.2] | 4.0 | 0.0 | VRAM Total Bandwidth 77.1%, VRAM Read Bandwidth 77.1%, VidL2 Throughput 24.4% | 1.5 | 3.1 | 15.5 | 9 |
| bw_ld_vram_2G_w4_u8_ro_24warps | VRAM | w4_u8_ro stream 24 warps/SM (48 regs) | 1362.3 [1357.9, 1362.5] | 4.0 | 0.0 | VRAM Total Bandwidth 77.1%, VRAM Read Bandwidth 77.1%, VidL2 Throughput 24.4% | 1.5 | 3.1 | 23.2 | 9 |
| bw_ld_vram_2G_w4_u8_rr | VRAM | w4_u8_rr stream 40 warps/SM (48 regs) | 1353.5 [1350.8, 1356.7] | 4.0 | 0.0 | VRAM Total Bandwidth 76.6%, VRAM Read Bandwidth 76.6%, VidL2 Throughput 24.3% | 1.5 | 3.1 | 37.1 | 9 |
| bw_ld_vram_2G_w4_u8_rw | VRAM | w4_u8_rw stream 40 warps/SM (48 regs) | 1354.1 [1350.9, 1356.6] | 4.0 | 0.0 | VRAM Total Bandwidth 76.7%, VRAM Read Bandwidth 76.7%, VidL2 Throughput 24.3% | 1.5 | 3.1 | 37.0 | 9 |

Excluded from the references:

- `bw_global_128_l1_32K`: register spills: 30 B of shared-memory and 0 B of local-memory traffic per 100 B loaded (the kernel uses neither)
- `bw_global_128_l2_32M`: register spills: 26 B of shared-memory and 0 B of local-memory traffic per 100 B loaded (the kernel uses neither)
- `bw_global_128_vram_2G`: register spills: 27 B of shared-memory and 0 B of local-memory traffic per 100 B loaded (the kernel uses neither)
- `bw_global_strided_vram_2G`: register spills: 2 B of shared-memory and 0 B of local-memory traffic per 100 B loaded (the kernel uses neither)
- `bw_ld_l1_16K_w2_u8_ro`: register spills: 3 B of shared-memory and 0 B of local-memory traffic per 100 B loaded (the kernel uses neither)
- `bw_ld_l1_16K_w4_u4_ro`: register spills: 12 B of shared-memory and 0 B of local-memory traffic per 100 B loaded (the kernel uses neither)
- `bw_ld_l1_32K_w2_u8_nt`: register spills: 3 B of shared-memory and 0 B of local-memory traffic per 100 B loaded (the kernel uses neither)
- `bw_ld_l1_32K_w2_u8_ro`: register spills: 3 B of shared-memory and 0 B of local-memory traffic per 100 B loaded (the kernel uses neither)
- `bw_ld_l1_32K_w2_u8_ro_16warps`: register spills: 3 B of shared-memory and 0 B of local-memory traffic per 100 B loaded (the kernel uses neither)
- `bw_ld_l1_32K_w2_u8_rr`: register spills: 3 B of shared-memory and 0 B of local-memory traffic per 100 B loaded (the kernel uses neither)
- `bw_ld_l1_32K_w2_u8_rw`: register spills: 3 B of shared-memory and 0 B of local-memory traffic per 100 B loaded (the kernel uses neither)
- `bw_ld_l1_32K_w4_u4_nt`: register spills: 13 B of shared-memory and 0 B of local-memory traffic per 100 B loaded (the kernel uses neither)
- `bw_ld_l1_32K_w4_u4_ro`: register spills: 12 B of shared-memory and 0 B of local-memory traffic per 100 B loaded (the kernel uses neither)
- `bw_ld_l1_32K_w4_u4_rr`: register spills: 12 B of shared-memory and 0 B of local-memory traffic per 100 B loaded (the kernel uses neither)
- `bw_ld_l1_64K_w2_u8_ro`: register spills: 3 B of shared-memory and 0 B of local-memory traffic per 100 B loaded (the kernel uses neither)
- `bw_ld_l1_64K_w4_u16_ro`: register spills: 9 B of shared-memory and 0 B of local-memory traffic per 100 B loaded (the kernel uses neither)
- `bw_ld_l1_64K_w4_u4_ro`: register spills: 13 B of shared-memory and 0 B of local-memory traffic per 100 B loaded (the kernel uses neither)
- `bw_ld_l2_32M_w2_u8_ro`: register spills: 4 B of shared-memory and 0 B of local-memory traffic per 100 B loaded (the kernel uses neither)
- `bw_ld_l2_32M_w2_u8_rr`: register spills: 4 B of shared-memory and 0 B of local-memory traffic per 100 B loaded (the kernel uses neither)
- `bw_ld_l2_32M_w4_u16_ro`: register spills: 10 B of shared-memory and 0 B of local-memory traffic per 100 B loaded (the kernel uses neither)
- `bw_ld_l2_32M_w4_u16_ro_16warps`: register spills: 10 B of shared-memory and 0 B of local-memory traffic per 100 B loaded (the kernel uses neither)
- `bw_ld_l2_32M_w4_u4_co`: register spills: 3 B of shared-memory and 0 B of local-memory traffic per 100 B loaded (the kernel uses neither)
- `bw_ld_l2_32M_w4_u4_nt`: register spills: 14 B of shared-memory and 0 B of local-memory traffic per 100 B loaded (the kernel uses neither)
- `bw_ld_l2_32M_w4_u4_ro`: register spills: 14 B of shared-memory and 0 B of local-memory traffic per 100 B loaded (the kernel uses neither)
- `bw_ld_l2_32M_w4_u4_rr`: register spills: 14 B of shared-memory and 0 B of local-memory traffic per 100 B loaded (the kernel uses neither)
- `bw_ld_l2_57800K_w4_u4_ro_gridstride`: register spills: 8 B of shared-memory and 0 B of local-memory traffic per 100 B loaded (the kernel uses neither)
- `bw_ld_vram_2094400K_w4_u4_ro_gridstride`: register spills: 8 B of shared-memory and 0 B of local-memory traffic per 100 B loaded (the kernel uses neither)
- `bw_ld_vram_2G_w2_u8_ro`: register spills: 3 B of shared-memory and 0 B of local-memory traffic per 100 B loaded (the kernel uses neither)
- `bw_ld_vram_2G_w4_u16_ro`: register spills: 10 B of shared-memory and 0 B of local-memory traffic per 100 B loaded (the kernel uses neither)
- `bw_ld_vram_2G_w4_u16_ro_16warps`: register spills: 10 B of shared-memory and 0 B of local-memory traffic per 100 B loaded (the kernel uses neither)
- `bw_ld_vram_2G_w4_u4_co`: register spills: 3 B of shared-memory and 0 B of local-memory traffic per 100 B loaded (the kernel uses neither)
- `bw_ld_vram_2G_w4_u4_nt`: register spills: 13 B of shared-memory and 0 B of local-memory traffic per 100 B loaded (the kernel uses neither)
- `bw_ld_vram_2G_w4_u4_ro`: register spills: 13 B of shared-memory and 0 B of local-memory traffic per 100 B loaded (the kernel uses neither)

## Rejections

0 rejected capture run(s), 0 rejected measurement(s) (details in the JSON). Flagged spread > 3 %: ["lat_tex_fetch_warm_48K"].
