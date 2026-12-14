# Continuidade dos benchmarks — 13/12/2026

Retomada a partir do estado encontrado no checkout e dos relatórios existentes até 11h31. A conversa compartilhada não pôde ser recuperada diretamente. Nenhuma alteração anterior foi revertida nesta rodada.

## A/B e repetição do candidato r2

Mesmo launcher `artifacts/gta-20261213/r2/WGR.exe` e runtime adjacente SHA-256 `CA00ED1976151E4714C751E8BF3CC22E86FD9193B555F4AC7BBDCACE9B9DBFBF`. Standard, câmera âncora, entrada isolada, quatro leitores WAL, scratchpad 16384 KiB, prioridade de warmup 12500, encoders antecipados, lotes 40 passes/192 draws/48 encoders, uniforms 2 MiB, estágio CPU compartilhado. O launcher anterior já impõe `-multiSample=0` devido à falha PostFX com MSAA; a comparação não muda essa configuração. Não equivale a comprovar MSAA máximo.

| Métrica | Belt ligado (anterior) | Belt desligado | Repetição desligado |
|---|---:|---:|---:|
| FPS mínimo (janelas amostradas) | 28,79 | 42,60 | 2,97 |
| FPS mediano | 45,73 | 56,70 | 32,77 |
| FPS máximo | 78,11 | 96,70 | 102,63 |
| 1% low (intervalos de frames) | 24,53 | 32,95 | 3,27 |
| RAM privada (bytes) | 7632191488 | 7528681472 | 7413198848 |
| RAM residente (bytes) | 3203473408 | 5185122304 | 4063240192 |
| VRAM dedicada (bytes) | 2580295680 | 2439790592 | 2444054528 |
| CPU média (%) | 19,39 | 21,80 | 19,44 |
| GPU motor mais ocupado (%) | 28,40 | 41,50 | 12,75 |
| RAM disponível antes (MiB) | 6231 | 5428 | 4219 |
| RAM disponível mínima amostrada (MiB) | 3073 | 635 | 110 |
| Pico páginas lidas/s do sistema | 10151 | 6672 | 37178 |
| Pior intervalo ativo (ms) | 56,88 | 69,34 | 572,12 |
| Caças destruídos | 18/18 | 18/18 | 18/18 |
| Integridade gráfica/física | Aprovada | Aprovada | Aprovada |

O primeiro teste sem belt teve formação mínima 85,50 FPS e detonação mínima 42,60 FPS. Nos frames lentos do log completo, a mediana da fase de upload foi 1,44 ms contra 3,05 ms com belt; finalização 3,39 contra 3,72 ms. Espera SQLite total 1 ms contra 9 ms. As condições de I/O e RAM variaram, logo não há prova causal de ganho de FPS. A repetição reprovou drasticamente. Ambos os novos testes concluíram 36 detonações sem novos draws ignorados na janela ativa. Os três testes reprovaram os gates de 60 FPS e 1% low. Nenhuma alteração de padrão ou executável promovido.

## Pressão do host e controle de comparação

Após a repetição, sem o jogo em execução, foram medidos 934 MiB disponíveis, commit do sistema 34.293.477.376 B e um processo `opera` com 16.739 MiB privados. O pagefile estava alocado em 24.078 MiB. A memória privada do Opera é comprometida, não necessariamente residente. A variação de pressão é uma interferência relevante, sem provar que seja a única causa dos stalls. Não encerramos processos de terceiros nem alteramos pagefile ou configurações do sistema.

`scripts/Benchmark-Gta.ps1` ganhou os parâmetros opcionais `-MinAvailableRamMiB` e `-MinCommitHeadroomMiB`: verifica a memória física e a margem de commit antes de iniciar o launcher; mantém valores padrão zero e o gate original de FPS. Registra limites e margem inicial no resumo. Isso previne iniciar comparações com condições iniciais inadequadas, não garante ausência de paginação durante a execução.

Logs preservados em `artifacts/dec13-r2-nobelt-{engine,output}.log` e `artifacts/dec13-r2-nobelt-repeat-{engine,output}.log`; resumos e recursos em `artifacts/perf-dec13-r2-nobelt*-*.json`. Não houve mudanças no runtime, recompilação, commit ou push nesta rodada. O próximo A/B deve começar com margem física e de commit comparáveis, com repetição de cada modo. Não promover StagingBelt nem mudar qualidade com base nestas amostras.
