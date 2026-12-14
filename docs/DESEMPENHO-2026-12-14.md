# Meta de 100 FPS sustentados — 14/12/2026

## Critério e ambiente

O teste de estresse deve concluir integralmente o cenário (Standard: 18 caças/36 detonações; Large: 54/108), sem falhas gráficas/físicas ou reinício. A meta de 100 FPS impõe orçamento máximo de 10.000.000 ns por frame, não somente média ou amostras de um segundo. O benchmark agora exige a cauda exata de intervalos da janela ativa (evento final, incluindo o último intervalo parcial), com contagem compatível com ceil(N/100), e compara o maior intervalo ao orçamento derivado de `MinimumFps`. Testes do bloco PowerShell real: 9.999.999 e 10.000.000 ns aprovados, 10.000.001 e 12.000.000 ns reprovados, cauda ausente reprovada. Não altera o runtime nem a qualidade.

Máquina: i7-13650HX, 20 CPUs lógicas, RTX 4060 Laptop. Todos os testes com pré-condições de pelo menos 4096 MiB disponíveis e 10240 MiB de margem de commit, contadores de recursos, câmera âncora, entrada isolada, quatro leitores WAL, scratchpad 16384 KiB, warmup prioritário 12500, 40 passes/192 draws/48 encoders, uniforms 2 MiB, estágio CPU compartilhado, early finish e StagingBelt desligado. MSAA permanece desativado pelo workaround já existente. Não foram encerrados aplicativos externos nem reduzida a qualidade nesta rodada.

## Cinco benchmarks reais

| Medida | r2 controle | r2 fast imports | r2 repetição | r3 experimental | r2 Large |
|---|---:|---:|---:|---:|---:|
| FPS mínimo amostrado | 37,74 | 55,61 | 33,79 | 35,81 | 41,77 |
| FPS mediano | 117,19 | 74,48 | 74,90 | 118,39 | 73,58 |
| FPS máximo | 128,98 | 106,18 | 106,39 | 139,23 | 88,52 |
| 1% low | 31,45 | 46,08 | 28,17 | — | — |
| RAM privada (bytes) | 7660527616 | 7516418048 | 7680884736 | 7464292352 | 7622270976 |
| RAM residente (bytes) | 5261721600 | 3168555008 | 5263327232 | 5118525440 | 2832699392 |
| VRAM dedicada (bytes) | 2580402176 | 2439802880 | 2582466560 | 2574516224 | 2578452480 |
| CPU média (%) | 18,15 | 19,78 | 18,95 | 17,65 | 18,65 |
| GPU motor ocupado (%) | 30,80 | 41,50 | 30,80 | 33,60 | 27,25 |
| Caças destruídos | 10/18 | 18/18 | 18/18 | 13/18 | 26/54 |
| Draws ignorados ativos | 6 | 0 | 0 | 153 | 0 |
| RAM disponível mínima amostrada (MiB) | 1411 | 3442 | 1217 | 1766 | 3313 |
| Pico páginas lidas/s | 16959 | 12627 | 18346 | 8634 | 26701 |
| Cenário completo | Não | Sim | Sim | Não | Não |

Todos reprovaram o gate de 100 FPS. As medianas altas dos cenários incompletos não são ganhos comparáveis. `WGR_FAST_IMPORTS=1` usa cache de handles de exportação por Store já existente; não houve mudança do padrão. Na melhor execução completa, formação mínima 97,49, mediana 100,22; detonação mínima 55,61, mediana 58,64; pior intervalo 50,028 ms. Na repetição, pior intervalo 107,91 ms. O perfil de frames lentos da melhor execução registrou medianas de upload 1,67 ms, finish 2,80 ms, submit 1,51 ms, completions 2,05 ms. Essas fases somam parte relevante do orçamento, mas não explicam todo o frame. A GPU não estava saturada. A espera de lock SQLite no intervalo ativo foi zero no controle e na repetição; no controle houve 87,8 s cumulativos de lookup de disco entre threads, não tempo de parede. Não concluir causalidade a partir de cenários e condições diferentes.

## Experimento de interface Wasm/host e reversão

`r3` substituiu as alocações de argumentos e resultados curtos em `coerce_args`, `host::export_call` e `mp::call` por SmallVec. 63/63 testes nativos release passaram, incluindo coercão inline e spill, e release compilou. Runtime SHA256 `D7D2AC54E7644A6223633527BEB3C9BF647A8087E19C2906B9575334E7CD1DD0`. Porém, o cenário abortou em `CopyOffMatrixSet` durante construção da draw list de pedestres. O mesmo crash ocorreu no r2 Large, logo não está demonstrado que SmallVec o causou. A alteração foi removida da árvore ativa por falta de validação de gameplay e arquivada em `artifacts/dec14-r3-source/`; binário em `artifacts/gta-20261214/r3/`. Não promover. Não sobrescrever o executável de referência r2, SHA256 do runtime `CA00ED1976151E4714C751E8BF3CC22E86FD9193B555F4AC7BBDCACE9B9DBFBF`.

## Bloqueios reais

O crash de skeleton é anterior ao r3: logs dos dois candidatos apontam `CopyOffMatrixSet` → `CPedBigPrototype::AddDataForEntity` → `CPedDrawHandler::AddToDrawList`. Há dump de uso de matrizes e aviso de pool do profiler de rede (não demonstrado como causa do trap de skeleton). Não remover asserts nem aumentar pools às cegas. MSAA 4x permanece com trap diferente em `grcEffect::BeginPass` chamado por `Static_PostFxDepthPass`, conforme log de 13/12. Ambos necessitam diagnóstico antes de anunciar qualidade máxima ou teste triplo completo.

Referências consultadas: documentação Wasmtime `Func::wrap`/`Func::call` e Khronos sobre gravação multithread de command buffers (`https://docs.wasmtime.dev/api/wasmtime/struct.Func.html`, `https://docs.vulkan.org/samples/latest/samples/performance/command_buffer_usage/README.html`). Essas referências fundamentam caminhos de investigação, não demonstram ganho de FPS. Logs e contadores em `artifacts/dec14-100-*-{output,engine}.log` e `artifacts/perf-dec14-100-*-{summary,resources}.json`. Nenhum commit/push, nenhuma configuração promovida.
