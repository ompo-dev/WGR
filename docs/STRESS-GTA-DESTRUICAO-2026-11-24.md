# Benchmarks de destruição real — 24/11/2026

## Cenário v4: âncora de câmera, formação contínua e isolamento de input

`-CameraAnchor` posiciona a formação em relação à coordenada real da câmera quando o modelo está disponível, mantendo a altura relativa ao jogador e o espaçamento anterior. Exige pelo menos sete observações consecutivas, abrangendo seis segundos, de todas as entidades intactas e visíveis antes da primeira detonação; reinicia a contagem se uma observação falhar ou o intervalo ultrapassar 1,5 s. Preserva 18/54 entidades, 36/108 ações e dez segundos de destroços. O cenário v2 continua disponível. O novo modo não fixa a câmera ou a posição de spawn por si só. A telemetria registra o movimento, sem capturar texto ou identidades de teclas.

Na primeira dupla v4, ambas as formações passaram, mas a câmera grande girou até 179,45 graus e se deslocou 76,39 m. O snapshot final revelou 13.747 eventos relativos do mouse e 724 eventos de teclado. `-IsolatedInput` é optativo, somente em modo de stress; rejeita entradas físicas destinadas ao jogo, impede captura do cursor e polling de gamepad e preserva controles de janela. Gate exige telemetria de isolamento, zero eventos aceitos de teclado/mouse e nenhuma tecla mantida. Não interfere no teclado/mouse de outros aplicativos. Não há save de campanha no diretório native-saves inspecionado; a hipótese de posição persistida não foi confirmada. A origem de spawn permanece variável.

Seis rodadas GTA reais, 4 leitores WAL, warmup prioritário 8192, 6 workers de encoder, limite 12, prelink e fast imports desligados. Primeiro par âncora sem isolamento, segundo com isolamento, terceiro com isolamento e 8 workers de I/O em vez de 16:

| Métrica | Std v4 | Large v4 | Std iso16 | Large iso16 | Std iso8 | Large iso8 |
|---|---:|---:|---:|---:|---:|---:|
| Caças destruídos | 18 | 54 | 18 | 54 | 18 | 54 |
| Formação visível (ms) | 6038 | 6023 | 6036 | 6027 | 6057 | 6050 |
| FPS mínimo | 15,98 | 25,83 | 17,87 | 55,74 | 14,90 | 40,75 |
| FPS mediano | 50,96 | 56,87 | 50,30 | 80,57 | 41,79 | 71,38 |
| Mediana detonações | 31,36 | 39,29 | 29,82 | 68,19 | 29,86 | 48,68 |
| Frames lentos | 445 | 1083 | 567 | 201 | 496 | 869 |
| Pior intervalo (ms) | 136,54 | 249,06 | 518,43 | 76,83 | 160,16 | 134,54 |
| CPU (%) | 16,72 | 17,83 | 16,57 | 17,19 | 14,99 | 17,63 |
| CPU ms-núcleo/frame | 62,08 | 57,16 | 56,67 | 43,49 | 64,37 | 55,39 |
| GPU motor mais ocupado (%) | 23,25 | 22,63 | 23,80 | 42,57 | 15,00 | 24,00 |
| RAM residente (GiB) | 4,86 | 4,58 | 4,47 | 4,85 | 4,44 | 4,92 |
| Memória privada (GiB) | 8,91 | 9,06 | 8,92 | 7,44 | 8,35 | 7,24 |
| VRAM (GiB) | 2,65 | 2,65 | 2,43 | 2,26 | 2,39 | 2,26 |
| I/O leitura (MiB/s) | 14,20 | 16,73 | 21,09 | 4,13 | 3,53 | 9,26 |
| Mundo (s) | 20,12 | 70,74 | 16,01 | 17,68 | 16,83 | 25,65 |
| Avisos física | 366 | 584 | 322 | 0 | 418 | 450 |
| Draws descartados | 21 | 903 | 3 | 3 | 11 | 3 |
| Rotação horizontal máxima (graus) | 76,88 | 179,45 | 0,84 | 0,07 | 0,97 | 0,08 |
| Deslocamento máximo câmera (m) | 59,31 | 76,39 | <0,01 | <0,01 | <0,01 | <0,01 |

Todas as cargas completaram, quatro com isolamento aprovado. A primeira dupla isolada nasceu praticamente na mesma coordenada e orientação; a dupla de 8 workers nasceu em regiões diferentes, inclusive o padrão em Paleto Bay, logo não há comparação causal de recursos/FPS entre configurações. Não alterar o padrão de I/O. Large iso16 apresentou 55,74 FPS mínimos, 80,57 medianos, 201 frames lentos, 3 draws descartados e zero avisos de física; ainda reprovou. Priorizar controle de spawn e estabilidade de carga antes de novos A/B, sem reduzir qualidade. O cenário v4 e isolamento permanecem optativos. 54 testes unitários, build release aprovados. Binário v2 restaurado e hash conferido. Evidências `artifacts/perf-cam4-{standard,large}-20261124-summary.json`, `artifacts/perf-camiso-{standard,large}-20261124-summary.json`, `artifacts/perf-camiso-io8-{standard,large}-20261124-summary.json` e logs, candidatos `artifacts/wgr-rage-camera-anchor-candidate.exe` e `artifacts/wgr-rage-isolated-camera-candidate.exe`.

## Cache de exports e redução de overhead dos imports Wasm

`WGR_FAST_IMPORTS=1` guarda os handles da tabela indireta e da função tipada de leitura da pilha no Store de cada instância, sem guardar o conteúdo mutável da tabela. O stack pointer continua a ser obtido antes de cada invoke; a rota genérica permanece para assinaturas diferentes. O contador atômico é atualizado apenas no fallback de stubs, que é o único consumidor da contagem. O modo está desligado por padrão. Fixture JIT original: 100 mil chamadas por rodada, seis rodadas alternadas; troca a função da tabela após aquecimento, provoca longjmp e verifica restauração da pilha e chamada de setThrew. A primeira fixture falhou por não inicializar o retorno como `host::call`; corrigida a fixture, sem suprimir a validação. Tempos sem cache 57,334 / 58,598 / 59,862 ms; com cache 25,520 / 25,971 / 25,796 ms. Mediana 58,598→25,796 ms (-56,0%, 2,27×). Este é o caminho de invoke, não o frame completo, e não inclui a economia do contador global.

Quatro testes GTA, mesmo binário e perfil, quatro leitores WAL, warmup prioritário 8192 e prelink desligado, variando somente fast imports:

| Métrica | Standard 0 | Standard 1 | Large 0 | Large 1 |
|---|---:|---:|---:|---:|
| FPS mínimo | 25,88 | 21,89 | 33,98 | 22,98 |
| FPS mediano | 45,71 | 39,81 | 43,40 | 43,96 |
| Mediana detonações | 29,78 | 30,35 | 41,01 | 32,97 |
| Frames lentos | 548 | 519 | 1379 | 1163 |
| Pior intervalo (ms) | 96,66 | 82,95 | 81,78 | 140,72 |
| CPU (%) | 15,68 | 16,35 | 17,93 | 17,00 |
| CPU ms-núcleo/frame | 58,88 | 66,83 | 72,55 | 70,29 |
| GPU motor mais ocupado (%) | 23,50 | 25,25 | 18,83 | 26,29 |
| RAM residente (GiB) | 5,00 | 4,63 | 5,22 | 4,72 |
| Memória privada (GiB) | 8,23 | 8,45 | 8,76 | 9,08 |
| VRAM (GiB) | 2,40 | 2,65 | 2,77 | 2,53 |
| I/O leitura (MiB/s) | 6,21 | 6,90 | 7,21 | 10,20 |
| Mundo (s) | 17,30 | 16,18 | 15,38 | 14,92 |
| Avisos física | 418 | 486 | 0 | 0 |
| Draws descartados | 8 | 0 | 34 | 20 |
| Destruídos | 18/18 | 18/18 | 54/54 | 54/54 |
| Pico visível | 18 | 18 | 7 | 32 |
| Amostras formação íntegra | 6 | 6 | 0 | 0 |

Nenhum teste aprovado. Standard 1 preservou todos os draws medidos, mas teve menor FPS e mais avisos de física. Large não apresentou formação completa visível em nenhuma rodada; comparações de FPS e recursos entre essas execuções não são equivalentes. É necessário controlar a câmera antes de atribuir ganhos causais às mudanças de runtime. Manter fast imports desligado. Binário v2 restaurado e SHA-256 conferido. 53 testes unitários e build release aprovados. Evidências `artifacts/perf-fastimp{0,1}-{standard,large}-20261124-summary.json` e logs; candidato `artifacts/wgr-rage-fast-imports-candidate.exe`.

## Pré-vinculação de instâncias Wasmtime

`WGR_PRELINK_THREADS=1` cria um `InstancePre<HostState>` único no runtime, compartilhando as definições dos imports e a memória do guest; cada thread mantém seu próprio Store, estado de pthread, TLS e instância. O padrão permanece desativado. Fixture original usa 256 imports, 64 instâncias em quatro threads, seis rodadas alternadas; verifica que o import retorna o identificador da própria thread e que todas as instâncias referenciam a mesma memória compartilhada. Medições sem pré-link: 12,710 / 12,514 / 13,551 ms; com pré-link: 0,408 / 0,341 / 0,335 ms. Mediana 12,710→0,341 ms (37,3× mais rápido, exclui construção única do prelink e compilação do módulo). Não é uma medição de FPS, nem usa o binário proprietário na fixture.

Quatro testes GTA reais, mesmo candidato, 4 leitores WAL, aquecimento prioritário 8192, alternando `WGR_PRELINK_THREADS=0/1`:

| Métrica | Standard 0 | Standard 1 | Large 0 | Large 1 |
|---|---:|---:|---:|---:|
| Caças destruídos | 14/18 | 18/18 | 54/54 | 54/54 |
| Formação completa (amostras) | 6 | 6 | 6 | 2 |
| FPS mínimo | 21,83 | 31,76 | 56,70 | 27,95 |
| FPS mediano | 64,02 | 58,71 | 79,61 | 53,48 |
| Frames lentos | 196 | 593 | 134 | 1185 |
| Pior intervalo (ms) | 197,52 | 97,07 | 64,32 | 121,32 |
| CPU (%) | 17,24 | 16,09 | 17,01 | 17,31 |
| CPU ms-núcleo/frame | 60,19 | 52,08 | 42,50 | 64,97 |
| GPU motor mais ocupado (%) | 26,00 | 34,00 | 37,71 | 16,17 |
| RAM residente pico (GiB) | 4,51 | 4,76 | 4,95 | 5,11 |
| Memória privada pico (GiB) | 7,51 | 8,44 | 7,51 | 9,22 |
| VRAM pico (GiB) | 2,39 | 2,39 | 2,26 | 2,53 |
| I/O leitura (MiB/s) | 43,96 | 9,33 | 5,28 | 11,03 |
| Mundo (s) | 17,16 | 16,36 | 14,55 | 15,62 |
| RAM livre mínima (MiB) | 513 | 358 | 419 | 299 |
| Avisos de física | 184 | 357 | 0 | 0 |
| Draws descartados na janela ativa | 2 | 2 | 1 | 1874 |

Standard 0 sofreu trap em `CopyOffMatrixSet`; Standard 1 completou carga, mas não FPS/física/render. Large 0 completou com física sem avisos, 56,70 FPS mínimos e um draw descartado. Large 1 destruiu todos os caças, porém teve apenas duas observações de formação completa (exigência cinco), perda de draws e regressão de memória/CPU por frame. Nenhuma rodada aprovada. O ganho de instanciação isolada não demonstra ganho sustentado no GTA; manter opção desligada. 52 testes do runtime e build release aprovados. Relatórios `artifacts/perf-prelink{0,1}-{standard,large}-20261124-summary.json`, logs respectivos, candidato `artifacts/wgr-rage-prelink-candidate.exe`. Binário v2 restaurado e hash conferido. O controle de crescimento do pool guest já é ilimitado por padrão no Windows; não há confirmação de relação com o scratchpad de física.

## Aquecimento prioritário limitado e integridade gráfica

Os logs anteriores mostraram até 37.288 pipelines pré-compilados e milhares de draws descartados enquanto aguardavam compilação. A arquitetura executa Wasm e GPU localmente: hospedagem remota de código/assets não transfere o custo da física ou renderização ao servidor. `WGR_HOT_PIPELINES=priority` ordena as receitas do histórico de uso antes das demais, mantendo o catálogo; `WGR_WARM_PIPELINE_LIMIT` limita apenas a compilação especulativa, nunca a compilação sob demanda. O script `-Warmup Priority -WarmPipelineLimit 8192` seleciona esse modo. O padrão histórico permanece inalterado. Contadores publicados por frame e amostrados por segundo permitem rejeitar perda de draws, espera por pipelines e erros de validação na janela ativa. Não constituem prova de igualdade pixel a pixel.

Quatro execuções com mesmo candidato, quatro leitores SQLite e mesmo perfil gráfico; única variável de configuração é a política de aquecimento:

| Métrica | Standard integral | Standard prioritário | Large integral | Large prioritário |
|---|---:|---:|---:|---:|
| Caças destruídos | 18/18 | 18/18 | 31/54 | 29/54 |
| FPS mínimo | 15,91 | 19,87 | 21,89 | 28,81 |
| FPS mediano | 37,84 | 40,75 | 69,55 | 66,14 |
| Frames lentos | 455 | 523 | 409 | 414 |
| Pipelines residentes pico | 35430 | 8278 | 32821 | 8195 |
| RAM residente pico (GiB) | 4,89 | 4,48 | 4,45 | 4,82 |
| Memória privada pico (GiB) | 8,69 | 8,15 | 8,05 | 7,50 |
| VRAM pico (GiB) | 2,41 | 2,40 | 2,41 | 2,39 |
| CPU (%) | 11,29 | 15,76 | 16,06 | 16,97 |
| CPU ms-núcleo/frame | 48,01 | 65,67 | 53,41 | 57,56 |
| GPU motor mais ocupado (%) | 25,33 | 20,25 | 25,50 | 26,20 |
| I/O leitura (MiB/s) | 12,18 | 6,81 | 6,26 | 7,13 |
| Mundo (s) | 18,79 | 15,89 | 16,88 | 15,16 |
| Draws descartados na janela ativa | 0 | 1 | 0 | 0 |
| Avisos de física | 310 | 391 | 615 | 460 |

Ambos Large foram encerrados automaticamente após saída prematura do runtime, com trap `CopyOffMatrixSet`. Ambos Standard completaram os alvos, porém falharam em FPS e física; a variante prioritária também descartou um draw. Menor número de pipelines e menor memória privada são resultados promissores, mas não garantem melhora causal de FPS, pois a carga e o tempo de vida diferem. CPU/frame piorou em ambos os pares. Nenhuma configuração aprovada. Binário experimental `artifacts/wgr-rage-warm-priority-candidate.exe`; relatórios `artifacts/perf-warm-{default,priority}-{standard,large}-20261124-summary.json` e logs. O runtime v2 anterior foi restaurado.

## Experimento com leitores WAL independentes

`DiskCache::open_with_readers` adiciona até oito conexões SQLite somente leitura, cada uma com orçamento de page cache de 512 KiB. Somente a consulta inicial usa as conexões adicionais; SHA-256, leitura limitada, revalidação do mapeamento e LRU/evicção permanecem no caminho existente. Quando todos os leitores estão ocupados, a consulta usa a conexão original. O padrão permanece zero leitores extras; `WGR_DISK_READERS=4` é experimental. O teste de corrupção/remapeamento e o teste concorrente com escritores passaram.

Fixture local com 16 threads, 2048 leituras de 128 KiB por rodada, seis rodadas alternadas, todos os bytes conferidos:

| Leitores extras | Tempo (ms) | Espera acumulada pelo mutex (ms) |
|---|---|---|
| 0 | 82 / 56 / 59 | 412 / 484 / 564 |
| 4 | 48 / 42 / 41 | 179 / 107 / 231 |

Mediana de tempo 59→42 ms (-28,8%) e espera 484→179 ms (-63,0%). O teste sintético não mede o FPS do GTA. 18 testes unitários do core, 1 integração, 51 unitários do runtime e build release passaram.

Quatro execuções GTA com o mesmo binário candidato e perfil gráfico, variando apenas `WGR_DISK_READERS`:

| Métrica | Standard 0 | Standard 4 | Large 0 | Large 4 |
|---|---:|---:|---:|---:|
| Caças destruídos | 17/18 | 11/18 | 54/54 | 54/54 |
| Formação completa (amostras) | 5 | 0 | 5 | 0 |
| FPS mínimo | 9,92 | 19,62 | 4,98 | 12,00 |
| FPS mediano | 51,68 | 69,09 | 30,96 | 58,71 |
| Frames lentos | 176 | 127 | 1053 | 665 |
| CPU ms-núcleo/frame | 73,56 | 50,83 | 95,40 | 59,45 |
| RAM pico (GiB) | 3,98 | 3,71 | 3,74 | 4,16 |
| Memória privada pico (GiB) | 8,28 | 7,44 | 9,42 | 9,52 |
| VRAM pico (GiB) | 2,41 | 2,40 | 2,67 | 2,79 |
| CPU (%) | 18,05 | 16,69 | 16,10 | 17,41 |
| GPU motor mais ocupado (%) | 29,33 | 28,33 | 19,75 | 32,86 |
| Leitura processo (MiB/s) | 30,70 | 9,94 | 10,10 | 11,66 |
| Mundo (s) | 64,28 | 26,83 | 20,07 | 24,99 |
| RAM livre mínima (MiB) | 157 | 205 | 183 | 175 |
| Avisos scratchpad | 138 | 54 | 691 | 72 |
| Blocos verificados no período ativo | 2070 | 2003 | 2655 | 3206 |
| Espera acumulada SQLite (ms) | 11344 | 1215 | 6242 | 1570 |
| Espera SQLite por bloco (ms) | 5,48 | 0,61 | 2,35 | 0,49 |

O controle padrão sofreu trap em `CopyOffMatrixSet`; a variante padrão com 4 leitores reiniciou o runtime e o launcher foi fechado para não misturar sessões. Large 0 completou a carga mas falhou na integridade física e no FPS. Large 4 destruiu todos os alvos, porém teve máximo de 51 simultaneamente visíveis e não atingiu a formação completa exigida. Nenhuma execução foi aprovada. A queda da espera SQLite normalizada por bloco é promissora, mas as cargas não são equivalentes e a pressão de paginação é extrema; não atribuir a diferença de FPS ou física à otimização. A variante de 4 leitores não será padrão sem repetição com carga íntegra. O binário v2 anterior foi restaurado e hash conferido.

O script de benchmark agora identifica múltiplos processos nativos por PID e criação, rejeita reinício ou saída prematura observada e exige telemetria de física presente e sem avisos para aprovação. Isso impede misturar sessões e aceitar uma carga sem informação de integridade. Relatórios: `artifacts/perf-wal{0,4}-{standard,large}-20261124-summary.json`, logs e `artifacts/wgr-rage-wal-readers-candidate.exe`.

## Auditoria ponta a ponta: uploads, física e pressão de memória

O caminho inspecionado vai do guest Wasmtime (`main.rs`, `host.rs`, `mp.rs`), leitura e verificação do cache (`remote.rs`, `assets.rs`), ring de comandos e uploads (`gpu.rs`) até a submissão wgpu e a telemetria (`bridge.rs`, `Benchmark-Gta.ps1`). A reserva virtual de memória64 não equivale ao working set; não reduzir guardas ou validação do Wasm. A fila de GPU deve manter a ordem dos uploads e dos draws.

Alterações isoladas nesta rodada: snapshot reutilizável de uploads de buffers de até 1 MiB (mantém a cópia do payload da memória compartilhada e a ordenação do staging); contador atômico de avisos de scratchpad da física, com amostragem de mensagens idênticas em potências de dois e opção `WGR_VERBOSE_PHYSICS_WARNINGS=1` para registro integral. Erros fatais e demais mensagens não são suprimidos. Telemetria de FPS inclui a contagem cumulativa, e o gate reprova avisos observados. Isto não corrige a física do guest: operações abortadas devem continuar sendo tratadas como falha de fidelidade.

Logs históricos: 393 avisos na execução padrão v2, zero na grande v2 concluída, 282 na grande v3 interrompida, 778 na grande com 36 lotes interrompida. A associação com `CopyOffMatrixSet` é uma pista, não prova de causalidade. Não modificar o binário proprietário nem contornar traps ou sombras. Não foi comprovada solução para o limite interno de scratchpad.

| Métrica | Padrão (incompleto) | Grande (completo) |
|---|---:|---:|
| Caças destruídos | 0/18 | 54/54 |
| FPS mínimo | 0,99 | 39,68 |
| FPS mediano | 53,64 | 77,38 |
| Frames lentos | 84 | 271 |
| Pior intervalo (ms) | 3121,02 | 83,06 |
| RAM residente pico (GiB) | 3,46 | 3,61 |
| Memória privada pico (GiB) | 6,46 | 7,68 |
| VRAM pico (GiB) | 1,90 | 2,28 |
| CPU (%) | 5,56 | 16,10 |
| GPU motor mais ocupado (%) | 5,8 | 22,86 |
| CPU ms-núcleo/frame (estimativa) | 28,50 | 43,64 |
| RAM disponível mínima (MiB) | 205 | 184 |
| Páginas de entrada/s, pico do sistema | 93750 | 23870 |
| Mundo (s) | 77,88 | 138,32 |
| Avisos de scratchpad observados | 0 | 0 |

O padrão criou 18 caças, iniciou apenas uma detonação e não confirmou destruição. Zero avisos não demonstra integridade de uma carga incompleta. A grande completou 54 alvos, mas reprovou FPS e carregamento. A pressão extrema de memória torna a comparação inconclusiva; working set reduzido pode significar paginação, não eficiência. Próxima prioridade técnica: medir memória comprometida por subsistema, reduzir contenção do cache sem dispensar SHA-256, diagnosticar o orçamento interno de física do guest em vez de reduzir efeitos, e reproduzir carga idêntica. Não promover o candidato `artifacts/wgr-rage-upload-log-candidate.exe`. Evidências: `artifacts/perf-destr-upload-log-{standard,large}-20261124-summary.json` e logs correspondentes. O runtime v2 foi restaurado.

O benchmark anterior mantinha os caças invencíveis e detonava explosões no chão. A nova carga cria entidades reais, mantém uma formação aérea intacta por seis segundos, remove a proteção de cada alvo, chama `ExplodeVehicle` e uma explosão adicional na posição do caça. Os destroços permanecem por dez segundos após a última detonação. O jogo normal não ativa o teste.

| Perfil | Caças | Formação | Ações de detonação | Janela após mundo |
|---|---:|---|---:|---:|
| Standard (padrão) | 18 | 3 × 6 | 36 | 40 s |
| Large | 54 | 9 × 6 | 108 | 70 s |

```powershell
& scripts/Benchmark-Gta.ps1 -StressProfile Standard -Tuned -ResourceCounters -Name destr-padrao -Fps 0
& scripts/Benchmark-Gta.ps1 -StressProfile Large -Tuned -ResourceCounters -Name destr-grande -Fps 0
# Jogo normal sem carga artificial, para diagnóstico separado:
& scripts/Benchmark-Gta.ps1 -StressProfile None -ResourceCounters -Name jogo-normal -Fps 0
```

O script exige eventos de término, alvos únicos, contagem de destruição confirmada por `IsEntityDead`, cinco observações de formação completa e visível, FPS mínimo e zero frames acima de 16,667 ms. Relata FPS por criação, formação, detonação e destroços. Amostras após a limpeza não entram no FPS ativo. A coleta de recursos passou a serializar o histórico só ao final; a versão atual limita os intervalos de CPU/I/O ao período ativo estimado. Os relatórios iniciais abaixo foram gerados antes desse último ajuste de recursos. Os logs preservam eventos brutos.

## Primeiras medições com destruição confirmada

| Métrica | Standard | Large |
|---|---:|---:|
| Caças criados, detonados e mortos | 18/18 | 54/54 |
| Detonações | 36 | 108 |
| Máximo visível | 18 | 54 |
| FPS mínimo amostrado | 20,86 | 57,64 |
| FPS mediano ativo | 46,70 | 82,43 |
| FPS máximo | 113,34 | 109,55 |
| Mediana na formação | 75,51 | 86,47 |
| Mediana nas detonações | 29,80 | 66,64 |
| Mediana nos destroços | 38,66 | 80,44 |
| Frames lentos | 530 | 140 |
| RAM pico (GiB) | 4,91 | 5,11 |
| VRAM pico (GiB) | 2,41 | 2,28 |
| Carregamento do mundo (s) | 15,88 | 15,93 |

Ambos completaram a carga, mas reprovaram o gate de desempenho. O perfil grande contém três vezes mais entidades e ações, não necessariamente três vezes o custo computacional: a formação está mais distante e a área projetada/LOD pode mudar. Não comparar diretamente com o recorde de 82,31 FPS mínimos do teste anterior, que não destruía os caças.

## Limite encontrado na formação próxima

Uma variante experimental manteve os 18 caças próximos do padrão e adicionou 36 nas laterais. Todos os 54 apareceram simultaneamente, mas o runtime terminou durante a detonação (46 ações emitidas; 19 caças confirmados mortos na última observação anterior ao trap). `game.wasm` executou `unreachable` em `CopyOffMatrixSet`, na construção da lista de sombras de entidades fragmentadas. A causa exata não está estabelecida; o stack sugere um limite/erro no caminho de renderização de esqueletos e destroços do jogo. Não desativar sombras, validações ou qualidade para contornar o erro. A variante foi retirada do perfil oficial; a formação de 54 que completou a carga foi restaurada. Uma repetição padrão nessa etapa completou os 18 alvos e registrou 14,89 FPS mínimos e 37,80 FPS medianos; não houve ganho confirmado de performance.

Evidências locais: `artifacts/perf-destruction-v2-{standard,large}-20261124-summary.json`, logs correspondentes; `artifacts/destruction-v3-large-20261124-crash-engine.log`, `artifacts/destruction-v3-large-20261124-crash-output.log`, `artifacts/destruction-v3-nested-formation.patch`, e relatórios da v3. Os binários da primeira variante validada estão em `artifacts/WGR-stress-v2-candidate.exe` e `artifacts/wgr-rage-stress-v2-candidate.exe`. O binário histórico do recorde permanece preservado separadamente.

## Limite de lotes de encoder durante destruição

O log inicial mostrou cerca de 2996 draws e 167 passes por frame na formação padrão, contra 5996 draws e 593 passes durante destruição. O limite histórico de 12 batches por submissão com seis workers pode concentrar muito trabalho no encoder final. A variável experimental `WGR_ENCODER_MAX_BATCHES` aceita 2–64, mantendo `workers * 2` por padrão e a ordem original dos command buffers, sem alterar validações ou qualidade. Mesmo binário candidato nos testes 12 e 36, demais parâmetros iguais.

| Métrica | Standard 12 | Standard 36 | Large 36 (interrompido) |
|---|---:|---:|---:|
| Caças destruídos confirmados | 18 | 18 | 35 |
| FPS mínimo | 0,96 | 29,79 | 36,17 |
| FPS mediano ativo | 8,93 | 39,74 | 82,47 |
| Mediana detonações | 5,46 | 39,78 | 43,69 |
| Pior intervalo (ms) | 1897,12 | 68,89 | 243,38 |
| Frames lentos | 164 | 577 | 583 |
| CPU (%) | 14,16 | 17,72 | 16,82 |
| CPU ms-núcleo/frame (estimativa) | 86,17 | 71,97 | 38,92 |
| Working set pico (GiB) | 3,98 | 4,18 | 4,37 |
| Memória privada pico (GiB) | 8,52 | 7,89 | 7,48 |
| VRAM pico (GiB) | 2,41 | 2,41 | 2,28 |
| Motor GPU mais ocupado, média (%) | 8,8 | 18,0 | 22,67 |
| RAM disponível mínima (MiB) | 187 | 547 | 223 |
| Leitura processo (MiB/s) | 29,30 | 20,97 | 14,04 |
| Mundo (s) | 33,97 | 46,65 | 23,64 |

O controle sofreu pressão extrema de memória e paginação, e a carga gráfica variou: nas janelas pesadas 7257/697,7 draws/passes por frame (12) versus 7708/511,5 (36). Não atribuir a melhora de FPS exclusivamente ao limite. Working set menor durante paginação não significa menor consumo de memória. O teste grande reproduziu `CopyOffMatrixSet`/`unreachable` com 82 ações emitidas e 35 mortos confirmados na última observação, embora a formação seja a original v2. Logo nem a formação distante garante estabilidade em todas as execuções. Nenhuma das três rodadas cumpriu 60 FPS mínimos e zero frames lentos. Manter o limite original; não promover a candidata. Investigar o trap guest e a memória privada/pressão de paginação, sem reduzir sombras, detonações ou entidades. Relatórios e logs `artifacts/perf-destr-batch{12-std,36-std,36-large}-20261124-summary.json`, `artifacts/destr-batch36-large-20261124-crash-{engine,output}.log`, binário experimental `artifacts/wgr-rage-batch-limit-candidate.exe`. O runtime v2 validado anteriormente foi restaurado.
