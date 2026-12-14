# Continuação P0 — deformações e dependências

Base: `9edfc19`. Nenhuma configuração experimental foi ativada por padrão. Sem alterações de resolução, qualidade ou quantidade de entidades do cenário. MSAA continua desativado pelo workaround anterior.

## Pool de deformações

A inspeção local do construtor e dos consumidores do pool revelou 16 registros de 80 bytes em uma alocação global, com lista livre e destruição da alocação original pelo ponteiro base. O ajuste `WGR_DAMAGE_POOL_CAPACITY` (16..256) conserva a inicialização original, amplia a alocação e a capacidade registrada, zera e encadeia os registros adicionais antes da publicação do ponteiro. Não modifica a fila por veículo. A reescrita só ocorre com fingerprint exato do construtor e três pontos de instrução verificados. Uma fixture executada no Wasmtime verifica os registros, os ponteiros e os bytes de guarda antes/depois da alocação. O cache JIT inclui o parâmetro.

## Dependências da draw list

O limite 512 ocupa uma tabela embutida no objeto: 512 * 160 bytes a partir do offset 1888; o contador ocupa o offset 83808. Não é seguro aumentar o limite sem realocar os registros. O ajuste experimental `WGR_DRAW_DEPENDENCY_CAPACITY` (512..2048) amplia a alocação de 84528 bytes para 84528 + capacidade * 160 e usa a extensão alinhada ao final do objeto. Conserva todos os campos anteriores, o contador e a propriedade da alocação. O produtor e consumidor usam a mesma base nova; as duas checagens de capacidade são atualizadas conjuntamente, sem suprimir traps. A análise local identificou os dois acessos relevantes à tabela e o local de alocação. O patch exige SHA-256 do bundle inteiro, fingerprints dos três corpos de função e correspondência de todas as instruções previstas. A chave do cache JIT distingue a capacidade; a compilação experimental não apaga o cache padrão.

## Resultados de gameplay

R5: `artifacts/gta-20261214/r5-damage64/`, runtime SHA-256 `541948CE6C12126348FAC00509C7573164085946982B1EF0C81C297B0911FC90`. Dados compartilhados 800, deformações 64, dependências originais 512. R6: `artifacts/gta-20261214/r6-dep1024/`, runtime SHA-256 `0848440D5008EB46A3FD85DD6DE97813C2E8EAFB2FB1DEF1060329E99B5C1BFA`. Mesmas opções, mais 1024 dependências. Ambos Large (54 caças, 108 detonações), 70 s após o mundo, fast imports, pré-condições 4096 MiB de RAM e 10240 MiB de margem de commit.

| Métrica | R5 Large | R6 Large |
|---|---:|---:|
| FPS mínimo amostrado | 46,75 | 38,80 |
| FPS mediano | 72,56 | 50,66 |
| FPS máximo | 110,37 | 77,15 |
| 1% low | 45,00 | 35,46 |
| Pior intervalo ativo (ms) | 32,438 | 32,4095 |
| RAM privada (bytes) | 7665688576 | 7996194816 |
| RAM residente (bytes) | 5257138176 | 5452537856 |
| VRAM dedicada (bytes) | 2441932800 | 2582491136 |
| CPU média (%) | 18,29 | 17,54 |
| GPU motor mais ocupado (%) | 21,25 | 24,57 |
| Caças destruídos | 54/54 | 54/54 |
| Detonações | 108/108 | 108/108 |
| Draws ativos ignorados | 0 | 0 |
| Avisos de DamageDrawItems | 0 | 0 |
| Deformações omitidas | 0 | 0 |
| Avisos de veículos atravessando o mapa | 93 | 0 |
| Integridade gráfica | Aprovada | Aprovada |
| Integridade física | Reprovada | Aprovada |

R5 completou a carga sem crash pela primeira vez nesta sequência, mas apresentou avisos físicos; 93 avisos não significam necessariamente 93 veículos distintos. R6 completou sem falhas de integridade registradas. As cenas são diferentes: câmera R5 (-118, 6460, 32), R6 (1977, 3817, 33). Não atribuir causalidade à nova capacidade nem interpretar a comparação como A/B controlado. FPS mínimo e 1% low continuam abaixo de 100. Em R5, 775 frames lentos, mediana total 18,87 ms, upload 2,32 ms, finish 3,15 ms, submit 1,37 ms, completion 1,86 ms, resíduo mediano 9,673 ms; em R6, 1314 frames lentos, total mediano 21,07 ms. GPU não saturada. Nenhum executável principal substituído.

65 testes nativos release aprovados, incluindo fixture de extensão do pool e verificação do layout. Builds release gerados. A validação definitiva exige repetição sob cenários equivalentes, correção das quedas de veículos quando presentes, MSAA e 100 FPS sustentados. Logs e resumos: `artifacts/dec14-r5-damage64-large-*`, `artifacts/dec14-r6-dep1024-large-*`, `artifacts/perf-dec14-r{5,6}-*-summary.json`.

## Experimento com oito núcleos do guest

Mesmo executável R6 e parâmetros, `WGR_GUEST_CORES=8` em vez do padrão 4. `dec14-r6-dep1024-cores8-large` completou 54/54 e 108/108, zero draws ativos ignorados, zero avisos de DamageDrawItems e zero deformações omitidas. FPS mínimo/mediano/máximo 48,71/70,64/86,00; 1% low 46,00; pior intervalo 23,6627 ms. RAM privada 7444652032 B, residente 5089570816 B, VRAM dedicada 2439835648 B, CPU 19,88%, GPU 18,86%. RAM mínima amostrada 1990 MiB, três amostras de compiladores externos. Foram registrados 189 avisos de veículos atravessando o mapa; integridade física reprovada. Variação de cena, memória e atividade externa impede conclusão causal. Não promover oito núcleos nem as novas capacidades como padrão. Os três benchmarks reprovaram 100 FPS. A formação e o processamento de 54 caças foram concluídos nas três execuções, mas somente R6 com quatro núcleos aprovou os gates de integridade registrados. Clippy completo, smoke isolado, MSAA e otimização de FPS seguem pendentes.
