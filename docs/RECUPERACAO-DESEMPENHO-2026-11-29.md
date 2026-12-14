# Recuperação do renderer e controle de regressões

## Restauração

Em 29/11, os experimentos de warmup adaptativo, polling intermediário limitado, demanda estrita, compartilhamento de pipelines físicos Vulkan e compactação de receitas foram retirados da árvore ativa. O rastreador esparso já havia sido revertido e seu diff permanece arquivado. O backend wgpu-hal volta à dependência original do lockfile. Os 20 hunks experimentais removidos de `gpu.rs`, a cópia do HAL local, a fixture Vulkan e as demais alterações rastreadas anteriores permanecem em `artifacts/recovery-0037-source/`. Nenhum binário principal ou cache de assets foi apagado.

Mantidas as correções independentes: invalidação de samplers reciclados, pequenas alocações, bounds checks da memória64, verificação integral SHA-256, pins, paginação LRU, leitores WAL, replay de gameplay, opção de scratchpad e telemetria. Não se pressupõe ganho global de FPS dessas mudanças. O código experimental retirado não é necessário para compilar o runtime restaurado.

## Controle repetido

O executável `artifacts/pg6-refined-2130/WGR.exe` com o runtime adjacente foi reutilizado sem alterações no teste `recovery-control-0037`. Standard, câmera âncora, entrada isolada, 18 caças, 36 detonações, contadores de recursos, scratchpad 16384 KiB. Em comparação com `refined-control-2203`, FPS mínimo/mediano mudou de 13,88/56,58 para 3,99/11,90, apesar de ser a mesma build; 18 caças destruídos, dois draws ativos ignorados e física aprovada. Privados 9.415.454.720 B, residentes 3.713.294.336 B, VRAM dedicada 2.459.119.616 B, CPU 13,16%, GPU 20,5%, RAM disponível mínima 219 MiB, 20.305 páginas lidas/s no pico. Não é evidência causal de uma regressão do código. Logs completos em `artifacts/recovery-control-0037-{engine,output}.log`.

## Medição

O benchmark agora registra o hash SHA-256 do launcher e do runtime adjacente, a memória antes de abrir o jogo, amostras de compiladores externos ao processo testado e um indicador de pressão severa (menos de 512 MiB disponíveis). O hash adjacente identifica o arquivo junto ao launcher, não prova isoladamente que ele foi o binário efetivamente carregado. Não compare resultados como se fossem um A/B controlado quando as condições de memória, compilações concorrentes ou cenários forem diferentes. O gate de 60 FPS e os requisitos gráficos/físicos continuam intactos.

Validação da restauração: formatação verificada, 57/57 testes do runtime, dois testes JavaScript e `git diff --check` aprovados, release compilado. Duas advertências preexistentes de wgpu-core, Clippy completo ainda pendente. Candidato isolado `artifacts/pg6-recovery-0044/`, runtime SHA256 `31C0EF0EF9AB8A9A73FD653FB41262734E76767CCB764A1D5BFE3BF9E1072607`. Não promover automaticamente. Sem commit/push.

## Gameplay da restauração

`recovery-wal-0044`: renderer restaurado, quatro leitores WAL, scratchpad 16384 KiB, mesmo cenário Standard/câmera âncora. FPS mínimo/mediana/máximo 8,91/29,28/84,22; 18/18 caças destruídos, integridade gráfica e física aprovadas, zero draws ativos ignorados. Privados 8.996.016.128 B, residentes 3.625.484.288 B, VRAM dedicada 2.580.606.976 B, CPU 14,77%, GPU 16,75%; espera SQLite 4.116 ms em 11.012 leituras. RAM inicial disponível 4178 MiB, mínima 280 MiB, pico de paginação 39.730 páginas/s, zero amostras de compiladores externos. Em relação ao controle imediatamente anterior, FPS mediano foi 2,46x e memória privada caiu cerca de 400 MiB, mas VRAM/CPU aumentaram e as condições de paginação diferiram. Não demonstrou recuperação do resultado histórico de 56,58 FPS medianos, nem atingiu 60 FPS mínimos. Gate reprovado; não promover. Logs `recovery-wal-0044-{engine,output}.log`, resumo e recursos em `artifacts/perf-recovery-wal-0044-*.json`.
