# Reutilização exata de pipelines Vulkan

## Diagnóstico

O catálogo local de 33,55 MB continha 52.578 linhas, 52.173 receitas distintas, 871 pares VS/PS e 5.112 estados rasterizadores distintos. 50.225 receitas tinham bias habilitado (profundidade presente e constante ou slope não zero). Mantendo a distinção habilitado/desabilitado, a normalização somente dos três valores de bias deixa aproximadamente 2.295 combinações (95,60% menos). É uma estimativa de receitas, não de FPS, consumo ou número efetivo de pipelines físicos.

O desenho preserva a função do rasterizador: o pipeline físico continua com depth bias habilitado e `vkCmdSetDepthBias` recebe os mesmos valores de constante, clamp e slope que o caminho estático usaria. O caso desabilitado permanece distinto. A chave HAL compara exatamente a identidade única do layout e dos módulos, entry points, estados primitivo/de profundidade/de stencil/MSAA, atributos e slots de vértice, saídas de cor e multiview. Não usa apenas um hash como igualdade. Especializações e mesh shaders permanecem no caminho upstream. Naga IR imutável tem identidade própria, sem remover os workarounds do driver. Arc/Weak mantêm a vida útil do VkPipeline até a aposentadoria do último pipeline lógico; a compilação coalesce por chave, não por um mutex global durante o trabalho pesado.

## Evidências e pesquisa

- Khronos: https://docs.vulkan.org/guide/latest/depth.html e https://docs.vulkan.org/features/latest/features/proposals/VK_EXT_graphics_pipeline_library.html — estado dinâmico e divisão da compilação em componentes; GPL é uma próxima etapa, não implementada aqui.
- wgpu issue #9673: https://github.com/gfx-rs/wgpu/issues/9673 — pedido de suporte a depth bias por draw. Mantemos a semântica pública e a implementação local de HAL; não dependemos de recurso futuro.
- DXVK: https://github.com/doitsujin/dxvk/releases e https://github.com/doitsujin/dxvk/wiki/Driver-support — separação de compilação, estados dinâmicos e modelo de recursos de versões recentes; inspiração arquitetural, não cópia de código.
- ANGLE: https://github.com/google/angle/blob/main/src/libANGLE/renderer/vulkan/doc/PipelineCreation.md — cache de partes da GPL.
- Godot: https://docs.godotengine.org/en/latest/tutorials/performance/pipeline_compilations.html — compilação antecipada e variantes de shaders. Não introduzir ubershaders sem teste de equivalência.
- WarpL (preprint 15/04/2026): https://arxiv.org/abs/2604.13693 — investigação de problemas de compilação Wasm por inferência baseada em mutação. Wasure (05/02/2026): https://arxiv.org/abs/2602.05488 — metodologia multidimensional. Sightglass: https://github.com/bytecodealliance/sightglass — testes contínuos do Wasmtime/Cranelift. Comparar cargas representativas, não trocar engine por ranking genérico.
- Cache de assets: https://arxiv.org/abs/1512.00727 (TinyLFU) e https://arxiv.org/abs/2105.08770 (admissão sensível a tamanho). Medir primeiro traces reais; não assumir que política de cache web é automaticamente ideal para blocos de 128 KiB.

## Fixture física A/B, RTX 4060 Laptop

`vendor/muguet/tests/depth_bias_reference.rs`: 1024 variantes, 16 imagens de profundidade, troca de pipelines dentro do render pass, descarte/recriação de um alias. Quatro processos independentes em ordem A/B/B/A, mesma build.

| Modo | Tempo criação (ms) | Reutilizações físicas | Hash de profundidade |
|---|---:|---:|---|
| Estático | 21,804 | 0 | 7ae21b9561d39935 |
| Dinâmico | 1,186 | 1023 | 7ae21b9561d39935 |
| Dinâmico | 1,132 | 1023 | 7ae21b9561d39935 |
| Estático | 10,225 | 0 | 7ae21b9561d39935 |

Médias 16,0145 e 1,159 ms, aceleração 13,82x no microbenchmark de criação; todos produziram 16 resultados distintos de profundidade com o mesmo hash agregado. Não representa 13,82x de FPS. `scripts/Compare-DepthBias.ps1` permite repetir e salvar relatório JSON. O HAL local preserva licenças upstream MIT/Apache e versão 30.0.1. Lockfile só muda a origem de wgpu-hal.

## Gameplay inicial

`artifacts/pg6-dynamic-bias-2328/`, SHA256 do runtime `67972C834963FA880E3CFF08ECE0E9A0D4248ADAD5450D8886B11C3A54A8E399`. Standard, Vulkan, 1920x1200, warmup completo, scratchpad 16384 KiB, demanda estrita. Logs `dynamic-bias-full-2328-{output,engine}.log` e `perf-dynamic-bias-full-2328-{summary,resources}.json`.

49.261 pipelines lógicos, 118 pipelines físicos compartilhados, 47.750 reutilizações, warmup de 49.259 receitas em 22,9 s, zero skips/pending ativos e erros de validação; 17/18 caças destruídos. FPS mínimo 0, mediana 4,96, máximo 79,26. RAM privada 8.453.611.520 B, residente 2.800.791.552 B, VRAM dedicada 2.582.810.624 B, CPU média 12,74%, motor GPU mais ocupado 18,6%. RAM disponível mínima de 67 MiB e 37.013 páginas lidas/s no pico. Reprovado. Redução de residente sob paginação não é melhoria de consumo demonstrada. Compilação concorrente de outro projeto também ocorreu. O compartilhamento físico está comprovado, mas ainda faltava reduzir as estruturas lógicas.

## Segunda camada

`WGR_VK_COMPACT_WARMUP=1` só ativa quando Vulkan, depth bias dinâmico e demanda estrita estão habilitados. Agrupa receitas pelo JSON exato (normaliza apenas os três valores de bias quando habilitado e finito), restaura a receita original antes de compilar um representante e preserva as chaves exatas dos draws. A variante lógica faltante é construída sob demanda, com possibilidade de reuso físico. Não altera o catálogo original. A opção é experimental e desativada por padrão. Teste unitário verifica igualdade de grupo, preservação do restante e casos sem bias/sem profundidade. 60 testes nativos aprovados antes do segundo benchmark.

`compact-bias-2328`: 1740 pipelines preparados em 13,3 s; 347 grupos, 49.878 variantes especulativas dispensadas, pico 1883 pipelines lógicos. Standard completo 18/18, 36 detonações, integridade gráfica/física aprovada, FPS 5,94/18,86/58,29 (mínimo/mediana/máximo), 9.139.589.120 B privados, 3.257.253.888 B residentes, VRAM 2.593.239.040 B, CPU 13,15%, GPU 16,8%. Espera SQLite acumulada 45.401 ms. RAM disponível mínima 215 MiB. Reprovado por FPS; não promover.

`compact-bias-readers4-2328`: mesma build, quatro leitores WAL. 1861 pipelines lógicos, 18/18, integridade aprovada; FPS 3,96/24,79/37,74, privados 9.245.941.760 B, residentes 2.660.560.896 B, VRAM 2.593.468.416 B, CPU 12,66%, GPU 14,6%. Espera SQLite 10.553 ms em 11.147 leituras de disco. RAM disponível mínima 124 MiB. Reprovado.

## Terceira camada: leitores WAL e fila de acessos LRU

Referências: https://www.sqlite.org/wal.html e https://www.sqlite.org/isolation.html. `DiskCache::read` revalida a referência com uma segunda consulta WAL quando possui pool e bytes verificados; dados corrompidos permanecem no caminho de reparo serializado. A fila de acessos é drenada para uma transação separada; novos leitores não aguardam o mutex da fila durante a gravação. Em erro, os timestamps voltam à fila, preservando o mais recente. Flush tenta adquirir escritor a partir de 512 entradas e bloqueia a partir de 4096. A recência permanece aproximada por lotes; a verificação integral de hash e revalidação são preservadas.

Teste manual `compare_wal_reader_pool`: 16 threads, 2048 blocos verificados/rodada, ordem 0/4/4/0/0/4. Tempos 69/52/43/58/64/33 ms; espera cumulativa 597/4/1/489/602/3 ms. Medianas 64 contra 43 ms; espera 597 contra 3 ms. 24 unitários core + 1 integração + 60 nativos = 85 testes aprovados; JS RAM I/O e observador aprovados; release compilado. Dois benchmarks manuais ignorados na suíte automática, um executado separadamente.

`compact-wal-2328`: runtime SHA256 `553FC28A58A1507EF2450CB8122180CB4B30F7C55FDCC679C82701F70F5705B5`, candidato `artifacts/pg6-compact-wal-2328/`. Mesma configuração compacta com 4 leitores, novo código. FPS 10,89/53,52/117,11, formação mínima 71,27/mediana 79,89, detonação mínima 10,89/mediana 30,27, destroços mínima 25,78/mediana 51,60. 18/18 e 36 detonações, integridade gráfica/física aprovada, 555/1538 intervalos acima de 16,667 ms, pico 1845 pipelines lógicos. Privados 9.338.691.584 B, residentes 3.820.744.704 B, VRAM 2.585.448.448 B, CPU 12,62%, GPU 18%, 48,02 ms-núcleo/frame estimados. Espera SQLite acumulada 92 ms após 11.409 leituras na última amostra; 137.457 ms cumulativos de verificação (I/O + hash, múltiplas threads). RAM disponível mínima 92 MiB e paginação pico 39.672 páginas/s; compilação concorrente de outro projeto em parte do teste. A mediana melhorou 2,16x, mas não atribuir causalmente toda a diferença ao cache; a espera do mutex caiu de forma coerente com a fixture isolada. Gate de 60 FPS reprovado.

`scripts/Measure-WgrMemory.py` usa somente metadados de VirtualQueryEx. Snapshots `compact-wal-2328-memory-{boot,world}.json`: a maior alocação tem 3 GiB comprometidos e 18 GiB reservados não comprometidos, estáveis entre boot e mundo; privados totais 4.295.811.072 -> 6.523.633.664 bytes nos snapshots. Outra alocação privada de reserva 1 GiB cresceu de 97.124.352 para 441.647.104 bytes comprometidos. Não confundir endereços reservados com RAM física, nem atribuir as outras alocações a um único subsistema sem rastreamento adicional. Não reduzir heap arbitrariamente.

Pesquisa adicional de cache: https://arxiv.org/abs/2610.21035 (preprint de outubro de 2026), SIEVE/NSDI 2024 e S3-FIFO/SOSP 2023. A próxima comparação de políticas requer um trace real de acessos, métricas de latência e bytes, não somente hit rate de uma carga sintética. Binários principais preservados; nenhuma configuração experimental promovida, sem commit/push.

## Quarta camada: rastreamento de recursos e granularidade dos encoders (29/11)

Referências: https://docs.vulkan.org/samples/latest/samples/performance/command_buffer_usage/README.html e https://docs.vulkan.org/guide/latest/profiling.html. Gravação paralela pode reduzir CPU no caminho crítico, mas lotes muito pequenos adicionam overhead. No controle `compact-wal-2328`, 613 frames lentos registraram finish mediano 7,10 ms (pico 53,49 ms), submit 1,39 ms (pico 7,60), completions 2,47 ms (pico 18,78) e idle pico 542,32 ms; soma das fases não explica todo o frame. Não confundir espera do renderer por comandos com execução GPU.

`compact-wal-batch32-0005`: mesma build anterior, `WGR_ENCODER_BATCH_DRAWS=256`, `WGR_ENCODER_MAX_BATCHES=32`. FPS 12,91/47,68/84,29; formação 77,36/78,91; detonação 13,85/36,28; destroços 12,91/37,24. 18/18 destruídos, integridade gráfica/física aprovada. Privados 8.092.266.496 B, residentes 3.723.702.272 B, VRAM dedicada 2.586.562.560 B, CPU 17,59%, GPU 20,5%. 556 frames lentos, finish mediano 6,07 ms, upload 2,71, submit 1,62, completions 2,17. Espera SQLite 237 ms, verificação cumulativa 57.847 ms, 11.690 leituras, 12 fetches; RAM disponível mínima 211 MiB e paginação pico 15.761 páginas/s. Frente ao controle, RAM privada caiu 1,16 GiB, mas mediana regrediu e CPU subiu. Não promover. As condições de RAM e as cargas não são idênticas.

Em `wgpu-core/src/track/metadata.rs`, `iterate_bitvec_indices` usava shift e filtro de cada bit das palavras não vazias. Novo caminho esparso usa `trailing_zeros` e `word &= word-1` para produzir somente índices ativos em ordem crescente. Para palavras com mais de 16 bits ativos mantém o caminho denso original. `SelectedBits` separa iteradores e especializa fold; não altera barreiras, vida útil, estados ou validação. Teste direto do código extraído do arquivo com a dependência bit-vec 0.9.1 usada pelo runtime passou (tamanhos até 4097, strides 1/2/3/4/7/63/64/127).

`scripts/bench-sparse-tracker.rs`: 1024 palavras, 2048 repetições por medição, três medições por modo em ordem alternada, mediana. Todos os modos produzem índices idênticos. Primeiro caminho puramente esparso foi rápido em baixa ocupação mas regrediu em mapas densos; híbrido com branch por bit também reprovou. Seleção por palavra com fold especializado: 1/4/16/32/64 bits ativos, acelerações 10,04/6,60/2,67/0,985/0,973x. Medição com laço for: 15,89/10,41/3,44/0,953/0,979x (logs `artifacts/sparse-tracker-selected*.txt`). A pequena regressão em mapas densos permanece possível. Não é uma medição de FPS e a distribuição real de ocupação ainda não foi medida. 60 testes nativos passaram, release final compilado. Candidato `artifacts/pg6-sparse-tracker-0029/`, runtime SHA256 `5D57C49FC6FB962519B60291009B18F3E622BAF258AE236D8BF655B2A356710E`.

`sparse-tracker-0029`: configuração original de lotes, demais opções do controle WAL compacto mantidas. FPS 4,80/14,85/50,61; detonação 4,80/6,94; 18/18, 36 detonações, integridade gráfica/física aprovada. RAM privada 9.089.429.504 B, residente 4.162.981.888 B, VRAM 2.591.920.128 B, CPU 11,31%, GPU 15,75%. RAM disponível mínima 83 MiB, pico 13.085 páginas/s, espera SQLite 3.128 ms, 10.818 leituras de disco. Reprovado; não demonstrou ganho na gameplay e não é possível separar causalmente pressão de memória da alteração. Arquivei o patch em `artifacts/experimental-sparse-tracker-0029.patch` e restaurei somente o arquivo do rastreador ao estado inicial, preservando o executável experimental, o microbenchmark e todas as evidências.

`compact-wal-hot128-0032`: executável do controle WAL (sem alteração do rastreador), cache quente reduzido para 128 MiB. FPS 6,93/40,70/81,85; formação 76,37/78,41; detonação 6,93/13,85. 18/18, integridade gráfica/física aprovada; privados 8.732.520.448 B, residentes 4.007.657.472 B, VRAM 2.587.099.136 B, CPU 15,17%, GPU 20,25%. RAM disponível mínima 247 MiB, pico 14.574 páginas/s; espera SQLite 71 ms, verificação cumulativa 48.204 ms, 12.508 leituras, 3 fetches. Menos 578 MiB de privados frente ao controle original, mas FPS mediano menor. Não promover. Todos os benchmarks Standard, sem resolução ou qualidade reduzida. A distribuição de memória do alocador Vulkan ainda precisa ser medida separadamente com `Device::generate_allocator_report()`; as reservas virtuais não são uma medida da memória residente. Clippy completo e teste Large ainda pendentes. Sem commit/push; os binários principais permanecem intactos.
