# Aprendizados do PlayGreg6Web

Referência: https://github.com/PlayGreg6Web/playGreg6web (README e docs/END_GOAL.md, docs/STATUS.md). O WGR já possui execução Wasm nativa, cache em blocos, prefetch prioritário e streaming HTTP; não é necessário substituir essas camadas. A referência não declara licença: as alterações abaixo são implementações próprias, sem incorporação de código externo.

## Experimento 1: prefetch sem cópia de resposta

O prefetch web não tem consumidor para o buffer de resposta contíguo. Agora aguarda apenas os blocos necessários. Leituras sob demanda continuam retornando uma cópia com os bytes exatos, inclusive quando compartilham uma requisição especulativa. Os limites de cache, concorrência e tratamento de falhas não mudaram.

Microbenchmark local Node.js: 2.048 prefetches de 128 KiB, cache aquecido, mesma fonte sintética e orçamento de 256 KiB; controle do HEAD e candidato, ordem A/B/B/A/A/B. Instrumentação do construtor Uint8Array conta os buffers de resposta, não toda a memória do processo.

| Métrica | Controle | Candidato |
|---|---:|---:|
| Tempos das três rodadas (ms) | 132,18 / 130,96 / 168,62 | 8,41 / 8,98 / 10,91 |
| Mediana (ms) | 132,18 | 8,98 |
| Buffers temporários por rodada | 2.048 | 0 |
| Bytes de resposta temporários por rodada | 268.435.456 | 0 |
| Bytes carregados e retidos em cache | 131.072 | 131.072 |

`node tests/ram-io.mjs` e `node tests/session-observer.mjs` passaram. O teste de regressão instrumenta as alocações e valida cache frio/quente, leitura real e compartilhamento de uma requisição pendente. O ganho é específico ao microbenchmark; não representa FPS nem economia de RAM residente.

## Experimento 2: reutilização do buffer no transporte nativo

Quando um intervalo HTTP já verificado contém um único bloco, começa no offset solicitado e o Vec tem capacidade igual ao comprimento, transfere-se a propriedade do buffer ao cache quente, evitando uma cópia de até 128 KiB. Respostas de múltiplos blocos ou com capacidade excedente seguem pelo caminho anterior. A gravação no cache persistente, SHA-256, validação HTTP e limite de memória permanecem intactos.

## Próximas prioridades experimentais

1. Comparar pressão de memória e latência de streaming em replay fixo, com prefetch limitado e demanda prioritária.
2. Medir reutilização de buffers de staging e pipelines de GPU com fixtures determinísticas antes de mudar os padrões.
3. Investigar tradução de executáveis x86-64 e APIs de console separadamente; não é requisito para otimizar os ports Wasm existentes.

Não promover binários experimentais nem declarar meta de 60 FPS cumprida sem build, smoke e testes de gameplay comparáveis. As alterações locais anteriores foram preservadas.

## Baseline real de gameplay (28/11/2026)

Relatório local: `artifacts/perf-pg6-control-std-20261128-summary.json`. Foi usado o executável anterior, com cenário v2 e perfil Standard. O novo build foi interrompido sob pressão de memória; portanto esta execução não mede as otimizações desta rodada. A suíte nativa release passou 54/54 testes, e a formatação passou. A validação geral parou por tratamento de stderr do Cargo no Windows PowerShell, sem confirmação de Clippy ou smoke completos.

| Métrica | Controle |
|---|---:|
| FPS mínimo amostrado | 19,87 |
| FPS mediano | 92,19 |
| FPS máximo | 133,16 |
| Mediana na formação | 112,22 |
| Mínimo nas detonações | 28,80 |
| Mediana nas detonações | 46,17 |
| Mediana nos destroços | 53,55 |
| Caças destruídos | 18/18 |
| Detonações | 36/36 |
| Carregamento do mundo | 135,224 s |

O gate estrito não passou: cenário v2 não atende ao protocolo atual de câmera/isolamento e duração, e o mínimo ficou abaixo de 60 FPS. O usuário aprovou a experiência observada como direção de trabalho; o código é versionado sem substituir os executáveis instalados ou alegar equivalência entre o controle e o candidato.

## Gameplay manual e nova investigação de streaming

Sessão manual encerrada às 17:47:19 de 28/11/2026, 248,598 s de mundo aberto, 246 amostras: média 47,32 FPS, mínimo 25,43 FPS; considerando as 243 amostras com foco/captura, média 47,56 FPS, mínimo 26,99 FPS, máximo 85,96 FPS. O primeiro minuto ficou perto de 67 FPS e o último de 35 FPS. A RAM residente cresceu de 5.021 MiB ao fim dos primeiros 30 s para 6.942 MiB ao fim de 240 s. A cena e as ações do jogador variaram; isso não comprova vazamento nem causalidade. O log registrou 350+ MB de assets baixados e espera acumulada por mutex SQLite. Preservar a versão funcional como controle.

### Expulsão LRU paginada

`DiskCache` antes materializava todos os objetos em ordem LRU ao precisar de espaço. A nova consulta usa índice composto `(last_access,hash)`, páginas de até 128 candidatos e cursor lexicográfico, mantendo a ordem, pins, hashes protegidos, quota e verificação de integridade. Não altera saves, bundles ou qualidade gráfica. Referência de concorrência e checkpoints: https://www.sqlite.org/wal.html .

Microbenchmark de consulta SQL local, 43.063 linhas sintéticas, timestamps com empates, sete execuções em memória: mediana antiga 24,9069 ms (43.063 linhas); nova 0,0572 ms (128 linhas). Planos: a consulta antiga precisava de B-tree temporária para a última coluna da ordenação; o índice composto elimina essa etapa. Isso não mede o custo de deletar arquivos nem a latência total de streaming.

`cargo test -p wgr-core --release --locked --jobs 1 --target-dir target assets::tests -- --nocapture`: 12 passaram, 2 benchmarks manuais ignorados. O novo teste percorre páginas com os 150 primeiros objetos protegidos e confirma a ordenação por hash em empate, quota e caso sem candidato elegível. Benchmark manual separado de leitores WAL: 16 threads, 2.048 leituras verificadas por rodada; controle 71/64/68 ms, quatro leitores 51/42/41 ms. Manter configuração de leitores como experimental: não confundir ganho sintético com FPS.

## Rodada de 19:08 a 19:27

Logs manuais preservados em `artifacts/manual-20261128-190840-{output,engine}.log`: 450 amostras de mundo, 454,25 s, 44,97 FPS médios, 18,98 FPS mínimos, 72,49 FPS máximos. Pico residente 7.246 MiB. Em 21 janelas detalhadas, a correlação entre FPS e passes/frame foi -0,81; houve uma janela com 826,1 passes/frame. Correlacionar não prova causalidade. Foram registradas 173 leituras lentas (mediana 219,9 ms, máximo 3.364,2 ms).

O índice real de 47.880 objetos, copiado somente para memória, apresentou mediana de 37,6824 ms na consulta antiga versus 0,0728 ms na primeira página nova. As gravações com espaço disponível deixaram de forçar flush do LRU; o UPDATE usa comparação monotônica para evitar sobrescrever uma recência mais nova. A expulsão ainda sincroniza todas as recências.

O candidato `artifacts/pg6-candidate-191324/wgr-rage.exe` concluiu o teste leve (sem stress): mínimo 62,40 FPS, mediana 81,98 FPS e máximo 88,41 FPS. O gate de FPS passou, mas o de integridade gráfica não; não promover o binário por esse resultado. Não é comparação controlada com a gameplay manual.

Otimizações seguintes: armazenamento inline de até dois viewports/scissors e até oito entradas temporárias de bind group; clonagem do descritor de sampler somente em miss; construção tardia de mensagens de erro e relógio de diagnóstico somente quando habilitado. Transporte HTTP reserva capacidade limitada a 1 MiB a partir de Content-Length validado, preservando o limite de leitura e a verificação de Content-Range. Suíte nativa após as mudanças do renderer: 54/54; suíte core após alterações HTTP e LRU: 20 unitários + 1 integração, zero falhas, 2 benchmarks ignorados. O build combinado e gameplay correspondentes requerem validação própria.

## Pente-fino: 20:22–20:31

O replay misto anterior (`artifacts/manual-20261128-195735-output.log`) comprovou 18 caças e 6 carros destruídos, 36 detonações do cenário de caças, quatro estrelas, 924,32 m de deslocamento e 511,17 m de voo. Média geral 75,90 FPS em 604 amostras, incluindo um longo trecho pós-replay; 393 avisos de scratchpad e amostras de 0 FPS impedem aprovação. Durante caças: média 52,04, mínimo 27,80 FPS; carros/polícia: média 55,05, mínimo 49,63; voo: média 67,46, mínimo 31,79.

Alterações no código: invalidar o sampler nearest derivado ao destruir ou substituir um objeto State, impedindo que IDs reciclados reaproveitem um sampler antigo; publicar uma janela HTTP inteira no cache quente sob uma única aquisição de mutex, com alocações de blocos fora do lock; remover unpin redundante em leituras que retornam bytes verificados e não adquirem pins. O comportamento normal do jogo e as validações não foram reduzidos.

Investigação local do Wasm: a string `scratchpadsizekb` aparece no registro de parâmetros junto da descrição `[physics] Override the scratchpad size of physics.`. A opção experimental `WGR_PHYSICS_SCRATCH_KIB` é limitada a 1024–65536 KiB e não altera a configuração padrão quando ausente. O teste de 16384 KiB teve argumento confirmado nos logs do próprio jogo. `artifacts/pg6-scratch-2022-output.log` e `-engine.log`: 125 amostras, 125,951 s, média 60,43 FPS, mínimo 4,96, 18/18 caças, 36/36 detonações, 6/6 carros, quatro estrelas, 914,09 m de deslocamento, 399,57 m de voo, **zero avisos de scratchpad**, zero erros de validação e 21 draws pendentes/ignorados acumulados desde o boot (nenhum aumento durante as fases observadas). O voo não atingiu os 500 m exigidos. Pressão de memória e paginação extrema (7211 páginas lidas/s numa amostra, 344–732 MiB disponíveis durante a sessão) impedem atribuir as diferenças de FPS à alteração. Não declarar correção definitiva sem repetir o teste com controle de recursos e perfil Large. Não promover executável automaticamente.

Validação: 55/55 testes nativos release; build release nativo concluído; `node tests/ram-io.mjs`, `node tests/session-observer.mjs`, sintaxe do analisador e `git diff --check` aprovados. Binários principais preservados. Candidato isolado: `artifacts/pg6-scratch-2022/`.

## Comparação dos dois últimos logs e tentativa de warmup adaptativo

Logs independentes: `artifacts/manual-20261128-195735-output.log` e `artifacts/manual-20261128-203217-output.log` (a captura `pg6-scratch-2022-output.log` é um prefixo do segundo, não uma terceira partida). Até o término do replay misto, 124 amostras em cada sessão: médias ponderadas 60,83 e 60,32 FPS; mínimos 27,80 e 4,96 FPS; 3129/7596 e 1723/7544 intervalos acima de 16,667 ms. No voo da última sessão, 20,88 FPS aos 83,636 s, p99 177,459 ms, 32 leituras de disco, 18 ms de espera SQLite, 751 ms de verificação cumulativa entre threads, 3 fetches e 8 novos pipelines na janela. Na anterior houve também 21,84 FPS aos 348,402 s, sem novos fetches ou pipelines naquela janela; a queda não tem causa única demonstrada.

O renderer da última sessão preparou 49244 pipelines em 114,1 s. Adicionado `WGR_ADAPTIVE_WARMUP=1` exclusivamente experimental: prioridade para histórico quente, limite padrão experimental de 8192 compilações especulativas, admissão por RAM disponível e FPS e reserva de capacidade de compilação para demanda. O perfil normal continua igual. O loop drena resultados mesmo com warmup suspenso. A telemetria Windows registra RAM disponível, commit total/limite e duração de amostra. O piloto do replay usa controle real de pitch (111, referência https://docs.fivem.net/docs/game-references/controls/) com correção de altitude em vez de somente aceleração e yaw. O analisador separa replay ativo de tempo posterior, calcula médias ponderadas e vincula as piores janelas a deltas de I/O e pipelines; o gate estrito passa a exigir também frame pacing medido e nenhum intervalo acima do orçamento.

**Experimento reprovado, não promover:** `artifacts/pg6-adaptive-2036-{output,engine}.log`; build `artifacts/pg6-adaptive-2036/`. Perfil adaptativo + scratchpad 16384 KiB, 62 amostras de mundo, média 17,83 FPS (ponderada 16,58), mínimo 0, pico 205 pipelines, 700 draws pendentes/ignorados acumulados e zero erros de validação. RAM disponível mínima durante o mundo 422 MiB, commit máximo 32862 MiB, em máquina de 16 GiB. A formação/voo não terminou, portanto não há validação do novo piloto. A falta de RAM e o aquecimento insuficiente são fatores de confusão; não atribuir a regressão exclusivamente a um deles. Sessão experimental encerrada e binários principais preservados. Manter a opção desligada por padrão. O próximo experimento deve comparar perfis com memória e cenário controlados, preservando pipelines essenciais e sem reduzir a qualidade.

Validação desta rodada: 56/56 testes nativos release, build release nativo concluído, sintaxe e execução do analisador sobre os dois logs reais e `git diff --check` aprovados. Não houve commit/push nesta rodada.

## Pente-fino de CPU, memória64 e streaming (21:30)

O renderer deixou de invalidar o pipeline ativo quando um job independente conclui; a entrada Pending é substituída, e draws que ainda não tinham pipeline continuam tentando normalmente. A leitura/escrita da memória64 valida intervalos sem somas que possam transbordar e rejeita conversões que não cabem em usize. Strings UTF-8 válidas reaproveitam o buffer original; entradas inválidas mantêm a conversão lossy. A comparação do SHA-256 continua integral, mas sem alocar/formatar a representação hexadecimal em cada leitura. `put_batch_unpinned` permite persistir blocos cujos bytes já pertencem ao streaming sem adquirir pins desnecessários nem limpar os pins de outros consumidores. O singleflight opcional passou de stripes para locks por chave exata, com limpeza periódica de referências fracas; chaves diferentes não se bloqueiam por colisão. O modo experimental continua opt-in, assim como o aquecimento adaptativo reprovado.

Validação: 22 testes unitários do core + 1 integração + 58 nativos = 81 aprovados, 0 falhas; 2 benchmarks manuais ignorados. Testes JS de RAM I/O e observador de sessão, formatação e diff check aprovados. Build release concluído. Candidato isolado em `artifacts/pg6-refined-2130/`; runtime 30.411.264 bytes. Os binários principais não foram substituídos. Não houve nova gameplay nessa rodada: memória física disponível ao fim da compilação 3902 MiB, commit do sistema 25.106.345.984 bytes, com histórico recente de paginação intensa e testes inválidos por pressão de RAM. Não atribuir ganho de FPS às mudanças sem comparação controlada. Sem commit/push nesta rodada.

## Rodada de recursos e polling do driver (22:14)

Os cinco resumos `perf-refined-*-2203-summary.json` reprovaram o gate de 60 FPS; controle 13,88/56,58 FPS (mínimo/mediana), I/O8+early 2,98/12,88, I/O8 0,99/6,93, warm16k 0/28,82, guest8 0,99/32,73. Último log dessa rodada (`latest-20261128-221212-output.log`) tem 40 amostras de mundo, média 32,23, mínimo 0,99, 1205/1300 intervalos acima de 16,667 ms, zero avisos de física e 1029 draws ignorados acumulados. O log de fases do controle tem 486 frames lentos, mediana de finish 7,779 ms e pico 115,135 ms; picos submit 95,388 ms e completion 88,442 ms.

Mudança em `gpu.rs`: evitar serviço de completions sem mapas ou batches pendentes; opção `WGR_COMPLETION_POLL_US` (0–1000, padrão 0) limita consultas intermediárias sem limitar as chamadas no fim do frame e no caminho ocioso. A telemetria conta polls e adiamentos. O benchmark registra o valor da opção, backend e cache de driver. 59/59 testes nativos passaram, build release concluído; candidato `artifacts/pg6-poll-2214/` (hash B554C7525B30A09F959507E495D59D497B18CE7731FAD0720D85B31838EE7354).

Três novas execuções reais Standard, 1920x1200, 18 caças, 36 detonações, contadores de recursos habilitados, scratchpad 16384 KiB. Controle `refined-learn-2214`: mínimo 11,88, mediana 39,71, RAM privada 9456902144 bytes, residente 4831170560, VRAM dedicada 2591199232, CPU 15,33%, motor GPU 25,25%, 18/18 destruídos, zero skips ativos/falhas físicas. Histórico quente atualizado: 371 pipelines utilizados de 34235 residentes. Seletivo `refined-hot-learned-2214`: mínimo oficial 13,89 (há zeros fora da janela oficial), mediana 60,57, RAM privada 8877170688, residente 4587220992, VRAM 2575327232, CPU 15,25%, motor GPU 24,6%, pico 8239 pipelines, 18/18 destruídos, 12 skips ativos; gate reprovado. Poll500 com preparação completa `refined-poll500-2214`: mínimo 0, mediana 23,84, RAM privada 8597827584, residente 4550713344, VRAM 2315177984, CPU 9,97%, motor GPU 4,4%, 9/18 destruídos, 59 skips ativos, zero avisos físicos. 19161 adiamentos e 25954 polls no log final; gate reprovado. A redução de consumo deste último teste não é ganho válido porque a carga foi incompleta. Preservados os seis logs e três pares summary/resources. As posições iniciais e a pressão do sistema diferem; o AXON compilou simultaneamente em parte da rodada. RAM disponível mínima respectivamente 358, 323, 174 MiB; paginação pico 33092, 42651, 8051 páginas/s. Não promover nenhuma configuração experimental. Binários principais preservados, sem commit/push nesta rodada.

## Rodada de benchmarks reais (22:03)

Gameplay manual preservada em `artifacts/manual-20261128-215801-{output,engine}.log`: 182 amostras, mínimo 25,77, média 52,78, mediana 52,45 FPS; 131 abaixo de 60. Pico residente do runtime 4782 MiB, RAM disponível mínima 251 MiB, commit do sistema máximo 33445 MiB, zero draws ignorados/erros de validação. Resolução interna 1920x1200. Não há medições de CPU/GPU/VRAM dessa sessão manual.

Cinco execuções do mesmo candidato, cenário Standard v4, câmera ancorada, isolamento de input, scratchpad 16384 KiB, telemetria de frame e recursos. Relatórios `artifacts/perf-refined-{control,io8-early,io8-only,warm16k,guest8}-2203-{summary,resources}.json` e logs correspondentes. RAM e VRAM abaixo em GiB; CPU normalizada pelos 20 processadores lógicos; GPU é média do motor mais ocupado nas amostras; memória é pico da árvore de processos, não somente runtime.

| Perfil | Mínimo FPS | Mediana FPS | RAM residente | Privada | VRAM dedicada | CPU % | GPU % | Caças destruídos | Draws ignorados |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| Controle | 13,88 | 56,58 | 4,50 | 8,78 | 2,41 | 15,44 | 31,5 | 18 | 0 |
| I/O 8 + leitores 4 + singleflight + early finish | 2,98 | 12,88 | 4,46 | 8,22 | 2,28 | 16,59 | 14 | 18 | 86 |
| I/O 8 + leitores 4 + singleflight | 0,99 | 6,93 | 4,11 | 8,43 | 2,41 | 12,95 | 16 | 16 | 1 |
| Warmup priority 16384 | 0 | 28,82 | 3,17 | 8,77 | 2,41 | 10,73 | 21 | 18 | 320 |
| Guest cores 8 | 0,99 | 32,73 | 3,44 | 8,95 | 2,41 | 15,33 | 21,8 | 18 | 1029 |

Todos reprovaram o gate. Scratchpad sem avisos ativos em todos. RAM disponível mínima 260/228/219/18/248 MiB; picos de páginas lidas/s 17664/13202/30778/43716/28359. A câmera começou em regiões diferentes, portanto comparar perfis não constitui A/B causal estrito. Não promover os experimentos. No controle, 486 linhas de frame-phases: medianas dos frames lentos 21,40 ms total, 7,78 ms finish, 2,44 ms completion, 1,44 ms submit, 1,17 ms upload; pior frame 293,169 ms. No I/O+early, 491 leituras coalescidas e espera acumulada SQLite 548 ms contra 3646 ms no controle, mas a carga e o FPS diferem, não prova ganho global. Menor working set durante paginação não prova menor memória efetivamente necessária. Ajustado `Benchmark-Gta.ps1` para contar amostras zero como travamento e registrar scratchpad/adaptive/warmup limit no ambiente; sintaxe validada. Nenhum novo binário, configuração padrão ou FPS aprovado nesta rodada. Processos de teste encerrados, binários funcionais preservados.
