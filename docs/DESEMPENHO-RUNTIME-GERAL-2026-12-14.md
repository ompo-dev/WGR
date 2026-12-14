# Desempenho do runtime geral — 14/12/2026

Objetivo: otimizar o WGR como plataforma de execução de ports, não otimizar um título isolado. GTA V permanece um cenário pesado de validação. Os ajustes anteriores de capacidade de estruturas do jogo são restritos ao adaptador e ao bundle identificado por fingerprint; não fazem parte da ABI geral. Nenhuma configuração experimental ativada por padrão. Compatibilidade exige uma ABI de host implementada; não significa execução de qualquer EXE, ROM ou página HTML arbitrária.

## Núcleo e protocolo

`wgr-runtime`: a resolução de `step(i32,i32)->i32` é feita uma vez por instância/store. A chamada continua tipada, com tratamento de trap e limite de memória da sessão. A otimização se aplica a módulos que expõem esse contrato, não a toda chamada interna do guest. O decodificador `Ring` reutiliza a alocação de payload após o acknowledge e lê palavras alinhadas com uma validação de intervalo por comando. Mantém loads atômicos Acquire, publicação/acknowledge e limites originais (128 KiB). O buffer não é retido se exceder o limite. Não reutiliza dados de comandos anteriores; testes verificam identidade da alocação, payload menor, wrap/truncamento, desalinhamento, overflow e fim de memória.

Microbenchmarks release, máquina do usuário, sete rodadas alternadas por variante, mediana, sem outros compiladores. Para cada tamanho de payload, total de 1.048.576 palavras. Segunda execução com barreiras `black_box` simétricas por intervalo e mesma saída validada:

| Operação | Antes (ms) | Depois (ms) | Aceleração |
|---|---:|---:|---:|
| 262144 payloads de 4 palavras | 24,085 | 3,389 | 7,11x |
| 32768 payloads de 32 palavras | 18,332 | 0,525 | 34,94x |
| 4096 payloads de 256 palavras | 14,983 | 0,159 | 94,06x |
| 256 payloads de 4096 palavras | 13,968 | 0,111 | 126,06x |
| 100000 chamadas à exportação Wasm | 18,872 | 1,403 | 13,45x |

Primeira execução (barreiras não simétricas): 6,89x, 33,72x, 87,01x, 119,64x, 13,38x. São microbenchmarks de operações isoladas, não ganhos de FPS end-to-end. O adaptador Muguet usa seu próprio decoder; estes números não são transferíveis automaticamente ao GTA.

## Renderer nativo do adaptador

Evita travar mutex de resultados quando não há callbacks em voo. `WGR_COMPLETION_POLL_US` (0..1000, padrão 0) permite reduzir polls repetidos enquanto há comandos ativos; em idle e fronteiras de frame continua imediato, e os fences obrigatórios permanecem. Resultados prontos são publicados mesmo quando um poll é dispensado. Teste cobre o limite e a exceção de idle/frame. Referências: documentação Wasmtime `TypedFunc` e `Instance::get_typed_func`; documentação wgpu `Queue::on_submitted_work_done`/`Device::poll`.

R7 com intervalo 250 us, quatro núcleos do guest e opções R6 (capacidade compartilhada 800, deformações 64, dependências 1024): `artifacts/gta-20261214/r7-poll250/`, SHA256 runtime `1038D120DB2E7B67AFBB13399087AC61DD3B3FF7A5071A7821D275E2F563E1CD`. Carga tripla completa 54/54 e 108/108, zero avisos de integridade física, zero draws ativos ignorados, zero erros de validação. Sem redução adicional de qualidade (MSAA continua desativado pelo workaround anterior).

| Métrica | R6 quatro núcleos | R7 polling 250 us |
|---|---:|---:|
| FPS mínimo amostrado | 38,80 | 51,76 |
| FPS mediano | 50,66 | 75,16 |
| FPS máximo | 77,15 | 90,68 |
| 1% low | 35,46 | 45,22 |
| Pior intervalo ativo (ms) | 32,4095 | 25,6952 |
| RAM privada (bytes) | 7996194816 | 7384674304 |
| VRAM dedicada (bytes) | 2582491136 | 2443964416 |
| CPU (%) | 17,54 | 19,89 |
| GPU (%) | 24,57 | 21,29 |
| Integridade física/gráfica | Aprovada | Aprovada |

As cenas diferiram, portanto a melhora observada não comprova efeito causal do polling. Mediana da fase de completions nos frames lentos: 1,91 -> 1,90 ms; sem ganho expressivo demonstrado nessa fase. R7 teve 671 frames lentos, mediana total 17,82 ms. Ainda reprovado no gate de 100 FPS. Não promover o intervalo de 250 us como padrão. Logs `artifacts/dec14-r7-poll250-large-*`, resumo `artifacts/perf-dec14-r7-poll250-large-summary.json`.

## Validação independente de título

8 testes do `wgr-runtime` aprovados e 2 microbenchmarks executados, 66 testes nativos do adaptador aprovados e build release gerada. A fixture original Órbita executa seu WASM sem navegador. A fixture gráfica em `crates/wgr-player/tests/ring.rs` exercita upload, troca de render target, draw indexado, publicação e consumo do ring, wrap, conclusão GPU e verificação dos pixels. Modo `WGR_GENERIC_GPU_BENCH=1` usa 30 frames de 128/512/1024 draws e verifica a cor alternada, excluindo a publicação do produtor e a leitura de pixel do intervalo medido. É um teste sintético de submissão e conclusão GPU em alvos 4x4, não FPS de um jogo completo. P0: validade de ABI, integridade, limites e progresso; P1: paralelismo/streaming/renderização; P2: otimização orientada por métricas e cobertura de outros ports. Meta final e compatibilidade universal ainda não demonstradas.

Suíte `wgr-player --lib --test ring --test headless --test pthread_fixture`: 94 testes unitários aprovados, um de áudio físico ignorado, três testes de integração aprovados, incluindo renderização real e thread Wasm. Fixture normal: 64 draws/frame, 4 amostras, mediana 0,365 ms, pior 0,589 ms. Benchmark ampliado na NVIDIA GeForce RTX 4060 Laptop GPU, 30 amostras por carga e uma de aquecimento; todos os 93 pixels verificados:

| Draws/frame | Mediana (ms) | Pior (ms) | 1000/pior (frames sintéticos/s) |
|---|---:|---:|---:|
| 128 | 0,559 | 0,840 | 1190,90 |
| 512 | 1,958 | 2,545 | 392,97 |
| 1024 | 3,780 | 4,069 | 245,79 |

Reprodução: `$env:WGR_GENERIC_GPU_BENCH='1'; cargo test -p wgr-player --release --locked --test ring -- --nocapture --test-threads=1`. O teste mede o dreno, submissão e fence de conclusão; não inclui execução de lógica de jogo, streaming, produção dos comandos, readback de validação, apresentação em tela ou resolução de jogo. Não é prova de 100 FPS sustentados em jogos. Nenhuma comparação A/B completa do renderer genérico foi realizada.
