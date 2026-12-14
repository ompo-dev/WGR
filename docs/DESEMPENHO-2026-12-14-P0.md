# P0 — capacidade de dados compartilhados da draw list

Checkpoint inicial publicado em `96fe238`. Este segundo checkpoint trata um limite de integridade, não uma melhoria aprovada de FPS. O código de produção continua sem alteração de capacidade por padrão.

## Diagnóstico verificável

Inspeção local, somente leitura, do bundle previamente utilizado pelo runtime. O trap antigo em `CopyOffMatrixSet` ocorre após o dump de memória quando a quantidade de registros compartilhados alcança a capacidade da tabela. O inicializador `rage::dlDrawCommandBuffer::Initialise()` aloca 9.600 bytes (400 registros de 24 bytes), inicializa quatro registros por iteração e grava a capacidade 400 em um campo u16. A identificação usa o fingerprint SHA-256 do corpo original do inicializador, não offsets absolutos de código. Nenhum binário ou código proprietário extraído é publicado.

`WGR_DRAW_SHARED_CAPACITY` é experimental, opt-in, 400..1600 e múltiplo de quatro. Reescreve as três constantes verificadas em conjunto, conserva todas as checagens e rejeita inicializador desconhecido ou contagem de substituições diferente de três. A identidade do cache JIT inclui o parâmetro quando presente; o cache padrão não é apagado ao compilar a variante experimental. Testes cobrem valores inválidos, tamanho da alocação, limite do loop e capacidade registrada, e preservação de `unreachable`. A compilação real registrou `[patch] draw shared capacity 400 -> 800 (19200 bytes)`.

## Gameplay real, carga tripla e padrão

Mesma máquina e opções de renderer de 14/12, fast imports ligado, sem redução adicional de qualidade. R4 em `artifacts/gta-20261214/r4-shared800/`, runtime SHA256 `E822D70384712068C5A21266599590D04E067D07C1B83AA8D8526AE94E087F5C`. MSAA permanece desligado devido ao workaround anterior.

| Métrica | R2 Large anterior | R4 Large, 800 | R4 Standard, 800 |
|---|---:|---:|---:|
| FPS mínimo amostrado | 41,77 | 37,74 | 38,72 |
| FPS mediano | 73,58 | 78,53 | 74,10 |
| FPS máximo | 88,52 | 128,21 | 109,34 |
| 1% low | — | — | 30,80 |
| RAM privada (bytes) | 7622270976 | 7841001472 | 7924903936 |
| RAM residente (bytes) | 2832699392 | 5288087552 | 5270163456 |
| VRAM dedicada (bytes) | 2578452480 | 2580254720 | 2848837632 |
| CPU média (%) | 18,65 | 18,24 | 19,53 |
| GPU motor mais ocupado (%) | 27,25 | 25,71 | 27,20 |
| Caças destruídos | 26/54 | 43/54 | 18/18 |
| Detonações | 58/108 | 92/108 | 36/36 |
| Draws ativos ignorados | 0 | 0 | 0 |
| Avisos de DamageDrawItems | 8 | 13 | 0 |
| Deformações omitidas reportadas | 6 | 12 | 0 |
| Veículos atravessando o mapa (avisos) | 9 | 0 | 0 |
| Cenário completo | Não | Não | Sim |

O R4 Large ultrapassou a interrupção anterior (43 destruídos versus 26, mais 17), sem o dump de capacidade da primeira tabela; agora terminou em `Quitf`: `CreateDrawlistDependency out of dependencies, increase MAX_DEPENDENCY_COUNT`. O caminho original contém uma segunda checagem de 512 dependências, de layout diferente, com registros de 160 bytes. Não aumentar esse literal isoladamente: primeiro verificar todas as alocações e consumidores. O esgotamento de `DamageDrawItems` também continua independente. A melhora de conclusão parcial não é prova causal isolada porque as cenas e a memória disponível diferem.

R4 Standard: formação mínima 92,36 FPS, detonação mínima 41,74, destroços 38,72. Pior intervalo ativo 88,5946 ms. Passou na integridade gráfica/física ampliada, mas reprovou em desempenho. **Não promover a configuração como padrão.** Os dois testes novos reprovaram 100 FPS; não comparar medianas de cargas incompletas como ganho de gameplay.

## Gate de integridade

O benchmark registra o parâmetro experimental e lê o log completo do motor da sessão atual. A aprovação física agora requer zero avisos de scratchpad, esgotamento de DamageDrawItems, deformações omitidas e veículos atravessando o mapa. Ausência do log impede aprovação. Aplicado retroativamente aos logs anteriores: `fastimports` 0/0/0, repetição 2/2/0, Large 8/6/9 (damage/deformação/queda). A repetição anteriormente anunciada com física aprovada não passaria pelo novo critério mais completo.

Logs: `artifacts/dec14-r4-shared800-{large,standard}-{output,engine}.log`, resumos `artifacts/perf-dec14-r4-shared800-*-summary.json`. 63 testes nativos release (inclui o novo teste), 26 testes unitários do núcleo + 1 integração, 2 testes JavaScript, formatação e diff check aprovados; 2 microbenchmarks manuais do núcleo ignorados; Clippy completo e smoke isolado do player ainda pendentes. Nenhum executável principal substituído. P0–P2 e meta de 100 FPS ainda abertos: resolver dependências e deformações, reduzir custo do frame sob carga, validar MSAA e repetir os cenários completos.
