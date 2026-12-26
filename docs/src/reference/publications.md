# Publications

For the C++ programming model, start with the 2021 FCCM paper. For
measured frequency and routing results, use the 2023 journal study.
[Copy the BibTeX citation](https://tapa.build/research/#cite) or
[browse runnable designs](../tutorials/examples-catalog.md).

## Core Publications

### TAPA Compiler

#### Extending High-Level Synthesis for Task-Parallel Programs

*IEEE FCCM*, 2021. Yuze Chi, Licheng Guo, Jason Lau, Young-kyu Choi, Jie Wang, Jason Cong.

Chi and colleagues introduce TAPA's task API and coroutine scheduler. In their benchmarks against Vitis HLS, software simulation was 3.2× faster and iteration on quality of results was 6.8× faster. The two measurements cover different steps.

[Paper (PDF)](https://arxiv.org/pdf/2009.11389) · [Publisher](https://doi.org/10.1109/FCCM51124.2021.00032) · [Source](https://github.com/tuna/tapa) · [PageRank design](https://github.com/tuna/tapa/tree/main/tests/regression/page_rank)

#### TAPA: A Scalable Task-Parallel Dataflow Programming Framework for Modern FPGAs with Co-optimization of HLS and Physical Design

*ACM TRETS*, 2023. Licheng Guo, Yuze Chi, Jason Lau, Linghao Song, Xingyu Tian, Moazin Khatti, Weikang Qiao, Jie Wang, Ecenur Ustun, Zhenman Fang, Zhiru Zhang, Jason Cong.

Of 43 configurations, 27 completed in both flows. Their mean frequency rose from 234 to 311 MHz. The baseline failed placement or routing on the other 16. With AutoBridge those 16 averaged 274 MHz. Across the full set the authors report 147 versus 297 MHz.

[Results (PDF)](https://arxiv.org/pdf/2209.02663#page=19) · [Publisher](https://doi.org/10.1145/3609335) · [Source](https://github.com/tuna/tapa)

### Floorplanning and Physical Design

#### AutoBridge: Coupling Coarse-Grained Floorplanning and Pipelining for High-Frequency HLS Design on Multi-Die FPGAs

*ACM/SIGDA FPGA*, 2021. **(Best Paper Award)** Licheng Guo, Yuze Chi, Jie Wang, Jason Lau, Weikang Qiao, Ecenur Ustun, Zhiru Zhang, Jason Cong.

Study how to place tasks across dies and pipeline the channels between them. For the current command and output files, see the [floorplanning guide](../howto/floorplan.md).

[Paper (PDF)](https://www.csl.cornell.edu/~zhiruz/pdfs/autobridge-fpga2021.pdf) · [Publisher](https://doi.org/10.1145/3431920.3439289) · [Source](https://github.com/UCLA-VAST/AutoBridge)

#### RapidStream: Parallel Physical Implementation of FPGA HLS Designs

*ACM/SIGDA FPGA*, 2022. **(Best Paper Award)** Licheng Guo, Pongstorn Maidee, Yun Zhou, Chris Lavin, Jie Wang, Yuze Chi, Weikang Qiao, Alireza Kaviani, Zhiru Zhang, Jason Cong.

The authors partition a design so that placement and routing can run in parallel. They evaluate the approach on Alveo U250.

[Paper (PDF)](https://www.csl.cornell.edu/~zhiruz/pdfs/rapidstream-fpga2022.pdf) · [Publisher](https://doi.org/10.1145/3490422.3502361)

#### RapidStream 2.0: Automated Parallel Implementation of Latency-Insensitive FPGA Designs through Partial Reconfiguration

*ACM TRETS*, 2023. Licheng Guo, Pongstorn Maidee, Yun Zhou, Chris Lavin, Eddie Hung, Wuxi Li, Jason Lau, Weikang Qiao, Yuze Chi, Linghao Song, Yuanlong Xiao, Alireza Kaviani, Zhiru Zhang, Jason Cong.

A follow-up study uses virtual pins and partial reconfiguration to implement latency-insensitive partitions independently on Alveo U280.

[Paper (PDF)](https://jasonlau.io/research-papers/10.1145-3593025.pdf) · [Publisher](https://doi.org/10.1145/3593025)

#### RapidStream IR: Infrastructure for FPGA High-Level Physical Synthesis

*IEEE/ACM ICCAD*, 2024. Jason Lau, Yuanlong Xiao, Yutong Xie, Yuze Chi, Linghao Song, Shaojie Xiang, Michael Lo, Zhiru Zhang, Jason Cong, Licheng Guo.

An intermediate representation for physical synthesis with several HLS frontends, including TAPA and PASTA.

[Paper (PDF)](https://arxiv.org/pdf/2410.13079)

### Compiler Extensions

These research projects build on related ideas. Check the [CLI reference](cli.md) for the options supported by the released TAPA compiler.

#### TARO: Automatic Optimization for Free-Running Kernels in FPGA High-Level Synthesis

*IEEE TCAD*, 2022. Young-kyu Choi, Yuze Chi, Jason Lau, Jason Cong.

TARO removes redundant control logic from free-running kernels. The paper studies the trade-off on streaming and systolic designs.

[Paper (PDF)](https://about.blaok.me/pub/tcad22-taro.pdf) · [Paper](https://ieeexplore.ieee.org/document/9926183/)

#### TAPA-CS: Enabling Scalable Accelerator Design on Distributed HBM-FPGAs

*ACM ASPLOS*, 2024. Neha Prakriya, Yuze Chi, Suhail Basalama, Linghao Song, Jason Cong.

TAPA-CS partitions a design across several FPGAs and pipelines the connections between them. Its multi-FPGA flags belong to that research compiler.

[Paper (PDF)](https://arxiv.org/pdf/2311.10189) · [Source](https://github.com/UCLA-VAST/TAPA-CS)

#### PASTA: Programming and Automation Support for Scalable Task-Parallel HLS Programs on Modern Multi-Die FPGAs

*IEEE FCCM*, 2023. Extended in *ACM TRETS*, 2024. Moazin Khatti, Xingyu Tian, Yuze Chi, Licheng Guo, Jason Cong, Zhenman Fang.

PASTA synthesizes ping-pong buffers between tasks that need to access a block of data by index.

[Paper](https://about.blaok.me/publication/fccm23-pasta/)

#### Stream-HLS: Towards Automatic Dataflow Acceleration

*ACM/SIGDA FPGA*, 2025. Suhail Basalama, Jason Cong.

Stream-HLS uses MLIR to transform high-level programs into dataflow accelerators. The generated designs use TAPA to express task parallelism.

[Paper (PDF)](https://arxiv.org/pdf/2501.09118) · [Publisher](https://doi.org/10.1145/3706628.3708878) · [Source](https://github.com/UCLA-VAST/Stream-HLS)

#### PoCo: Extending Task-Parallel HLS Programming with Shared Multi-Producer Multi-Consumer Buffer Support

*ACM TRETS*, 2025. Akhil Raj Baranwal, Zhenman Fang.

PoCo explores shared buffers with several producers and consumers. TAPA's [ordinary streams](../concepts/streams.md) have one writer and one reader.

[Paper (PDF)](https://zhenman.github.io/files/J22-TRETS2025-PoCo.pdf)

## Application Papers

### Sparse Linear Algebra

#### Sextans: A Streaming Accelerator for General-Purpose Sparse-Matrix Dense-Matrix Multiplication

*ACM/SIGDA FPGA*, 2022. Linghao Song, Yuze Chi, Atefeh Sohrabizadeh, Young-kyu Choi, Jason Lau, Jason Cong.

Compare the regression designs to see how the same sparse matrix–dense matrix product uses different HBM layouts and on-chip memories.

[Paper (PDF)](https://par.nsf.gov/servlets/purl/10350115) · [Source](https://github.com/linghaosong/Sextans/tree/tapa) · [U55C design](https://github.com/tuna/tapa/tree/main/tests/regression/spmm/sextans-u55c-3x3floorplan) · [Split-memory design](https://github.com/tuna/tapa/tree/main/tests/regression/spmm/sextans-u280-split-bram-uram)

#### Serpens: A High Bandwidth Memory Based Accelerator for General-Purpose Sparse Matrix-Vector Multiplication

*ACM/IEEE DAC*, 2022. Linghao Song, Yuze Chi, Licheng Guo, Jason Cong.

Serpens distributes sparse matrix–vector multiplication (SpMV) across HBM channels. The repository includes designs with three different channel counts.

[Paper (PDF)](https://arxiv.org/pdf/2111.12555) · [Source](https://github.com/linghaosong/Serpens) · [16-channel design](https://github.com/tuna/tapa/tree/main/tests/regression/serpens-16ch) · [24-channel design](https://github.com/tuna/tapa/tree/main/tests/regression/serpens-24ch) · [32-channel design](https://github.com/tuna/tapa/tree/main/tests/regression/serpens-32ch)

#### High-Performance Sparse Linear Algebra on HBM-Equipped FPGAs Using HLS: A Case Study on SpMV

*ACM/SIGDA FPGA*, 2022. Yixiao Du, Yuwei Hu, Zhongchun Zhou, Zhiru Zhang.

HiSparse uses independent HBM channels for SpMV. TAPA's regression variant exposes memory through `mmap` interfaces.

[Paper (PDF)](https://www.csl.cornell.edu/~zhiruz/pdfs/spmv-fpga2022.pdf) · [Source](https://github.com/cornell-zhang/HiSparse) · [Regression design](https://github.com/tuna/tapa/tree/main/tests/regression/spmv-hisparse-mmap)

#### Callipepla: Stream Centric Instruction Set and Mixed Precision for Accelerating Conjugate Gradient Solver

*ACM/SIGDA FPGA*, 2023. Linghao Song, Licheng Guo, Suhail Basalama, Yuze Chi, Robert F. Lucas, Jason Cong.

A conjugate gradient solver combines a stream-oriented instruction set and mixed precision. The regression design uses 26 HBM channels.

[Paper (PDF)](https://arxiv.org/pdf/2209.14350) · [Source](https://github.com/UCLA-VAST/Callipepla) · [Regression design](https://github.com/tuna/tapa/tree/main/tests/regression/callipepla)

#### LevelST: Stream-based Accelerator for Sparse Triangular Solver

*ACM/SIGDA FPGA*, 2024. Zifan He, Linghao Song, Robert F. Lucas, Jason Cong.

Study how LevelST schedules dependent operations in a sparse triangular solve on an HBM-equipped FPGA.

[Publisher](https://doi.org/10.1145/3626202.3637568) · [Source](https://github.com/OswaldHe/LevelST)

#### HiSpMV: Hybrid Row Distribution and Vector Buffering for Imbalanced SpMV Acceleration on FPGAs

*ACM/SIGDA FPGA*, 2024. Manoj Bheemasandra Rajashekar, Xingyu Tian, Zhenman Fang.

The conference design adapts row distribution and vector buffering to sparse matrices with uneven row lengths. The journal extension adds matrix-dependent design choices.

[Paper (PDF)](https://zhenman.github.io/files/C33-FPGA2024-HiSpMV.pdf) · [Source](https://github.com/SFU-HiAccel/HiSpMV)

#### MAD-HiSpMV: Matrix Adaptive Design with Hybrid Row Distribution for Imbalanced SpMV Acceleration on FPGAs

*ACM TRETS*, 2025. Manoj Bheemasandra Rajashekar, Akhil Raj Baranwal, Xingyu Tian, Zhenman Fang.

The journal study uses matrix characteristics to choose a design for a particular input.

[Paper (PDF)](https://zhenman.github.io/files/J21-TRETS2025-MAD-HiSpMV.pdf) · [Publisher](https://doi.org/10.1145/3772082) · [Source](https://github.com/SFU-HiAccel/HiSpMV)

#### HiSpMM: High Performance High Bandwidth Sparse-Dense Matrix Multiplication on HBM-equipped FPGAs

*ACM TRETS*, 2026. Ahmad Sedigh Baroughi, Manoj Bheemasandra Rajashekar, Akhil Raj Baranwal, Zhenman Fang.

HiSpMM targets sparse–dense matrix multiplication on Alveo U280. The project uses TAPA to generate, simulate and run the accelerator.

[Paper (PDF)](https://zhenman.github.io/files/J23-TRETS2026-HiSpMM.pdf) · [Publisher](https://doi.org/10.1145/3774327) · [Source](https://github.com/SFU-HiAccel/HiSpMM)

### Graph Analytics

#### Accelerating SSSP for Power-Law Graphs (SPLAG)

*ACM/SIGDA FPGA*, 2022. Yuze Chi, Licheng Guo, Jason Cong.

SPLAG implements single-source shortest paths for power-law graphs. The project includes a parameterized C++ implementation for Alveo U280.

[Paper](https://about.blaok.me/publication/splag/) · [Source](https://github.com/UCLA-VAST/SPLAG)

### Systolic Arrays and Machine Learning

#### AutoSA: A Polyhedral Compiler for High-Performance Systolic Arrays on FPGA

*ACM/SIGDA FPGA*, 2021. Jie Wang, Licheng Guo, Jason Cong.

AutoSA generates systolic arrays from loop nests. Follow one of the regression designs to see the task graph produced for a specific numerical kernel.

[Paper (PDF)](https://par.nsf.gov/servlets/purl/10250371) · [Publisher](https://doi.org/10.1145/3431920.3439292) · [Source](https://github.com/UCLA-VAST/AutoSA) · [MM designs](https://github.com/tuna/tapa/tree/main/tests/regression/autosa) · [CNN design](https://github.com/tuna/tapa/tree/main/tests/regression/cnn) · [LU design](https://github.com/tuna/tapa/tree/main/tests/regression/lu_decompose)

#### FlexCNN: An End-to-End Framework for Composing CNN Accelerators on FPGA

*ACM TRETS*, 2023. Suhail Basalama, Atefeh Sohrabizadeh, Jie Wang, Licheng Guo, Jason Cong.

FlexCNN composes accelerators for networks including OpenPose and U-Net. The journal paper describes its TAPA code generator.

[Paper (PDF)](https://suhailb.github.io/uploads/papers/flexcnn.pdf) · [Publisher](https://doi.org/10.1145/3570928) · [Source](https://github.com/UCLA-VAST/FlexCNN)

### K-Nearest Neighbors

#### CHIP-KNN: A Configurable and High-Performance K-Nearest Neighbors Accelerator on Cloud FPGAs

*IEEE ICFPT*, 2020. Alec Lu, Zhenman Fang, Nazanin Farahpour, Lesley Shannon.

The authors explore configurable nearest-neighbor search on cloud FPGAs. The repository includes a TAPA implementation of the search pipeline.

[Paper (PDF)](https://zhenman.github.io/files/C19-FPT2020-CHIP-KNN.pdf) · [Source](https://github.com/SFU-HiAccel/CHIP-KNN) · [Regression design](https://github.com/tuna/tapa/tree/main/tests/regression/knn)

#### CHIP-KNNv2: A Configurable and High-Performance K-Nearest Neighbors Accelerator on HBM-based FPGAs

*ACM TRETS*, 2023. Kenneth Liu, Alec Lu, Kartik Samtani, Zhenman Fang, Licheng Guo.

The second design generates streaming TAPA kernels for nearest-neighbor search on FPGAs with high-bandwidth memory.

[Paper (PDF)](https://zhenman.github.io/files/J15-TRETS2023-CHIP-KNNv2.pdf) · [Publisher](https://doi.org/10.1145/3616873) · [Source](https://github.com/SFU-HiAccel/CHIP-KNN)

### Multi-FPGA Applications

#### SpectraFlux: Harnessing the Flow of Multi-FPGA in Mass Spectrometry Clustering

*ACM/IEEE DAC*, 2024. Tianqi Zhang, Neha Prakriya, Sumukh Pinge, Jason Cong, Tajana Rosing.

SpectraFlux uses TAPA-CS to split mass spectrometry clustering across a network of HBM-equipped FPGAs.

[Publisher](https://doi.org/10.1145/3649329.3657354)
