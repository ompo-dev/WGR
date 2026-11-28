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
