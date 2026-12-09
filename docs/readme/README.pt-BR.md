# diskseek

Ferramenta independente de índice e busca de nomes de arquivos para o disco inteiro.

[![Version](https://img.shields.io/badge/version-0.1.1-blue.svg)](../../VERSION) [![Rust](https://img.shields.io/badge/rust-2024-orange.svg)](../../Cargo.toml) [![License](https://img.shields.io/badge/license-MIT%20or%20Apache--2.0-green.svg)]

[English](../../README.md) | [中文](README.zh-CN.md) | [日本語](README.ja.md) | [한국어](README.ko.md) | [Español](README.es.md) | [Français](README.fr.md) | [Deutsch](README.de.md) | [Русский](README.ru.md) | **Português (BR)**

```powershell
diskseek search --text readme
```

## Recursos

- **Dois cliques e pronto** — Um único exe no Windows reaproveita ou inicia o serviço de índice, e a janela segue o tema claro/escuro do sistema.
- **Resultados enquanto digita** — Resultados paginados, ordenação por coluna, filtro de tipo e menu de contexto para abrir ou copiar um caminho.
- **Todos os discos em uma lista** — Todos os volumes configurados compartilham um índice; no Windows, os discos fixos locais por padrão.
- **CLI e scripts incluídos** — Sete ações: build, serve, search, status, rescan, shutdown e bench, no mesmo socket local.
- **Estado honesto** — Progresso com duas casas, contagem ao vivo, modo de coletor, motivo de degradação e elevação em `status`.
- **Código aberto e compilável** — MIT / Apache-2.0, app e CLI na mesma base de código; CLI e serviço cobrem Windows, macOS e Linux, o app desktop é Windows por enquanto.
- **Só nomes** — O conteúdo dos arquivos nunca é lido; não é busca de texto completo.

## Início rápido

No Windows, dê dois cliques em `diskseek-ui.exe`. Ele reaproveita um serviço em
execução ou inicia um em segundo plano. Você pode digitar enquanto o primeiro
índice é construído; os resultados aparecem ao terminar. A janela segue o tema
claro/escuro do Windows sem reiniciar. Fechar a janela não encerra o serviço.

No terminal:

```powershell
diskseek build --root C:/
diskseek serve
diskseek search --text readme
```

`build` escreve o primeiro índice, `serve` mantém tudo atualizado e responde, e
`search` se conecta ao serviço. Sem serviço, `search` retorna
`SERVICE_NOT_RUNNING` em vez de entregar dados antigos silenciosamente.

## As sete ações

| Ação       | O que faz                                   |
| ---------- | ------------------------------------------- |
| `build`    | Percorre as raízes e escreve um snapshot    |
| `serve`    | Fica residente, observa mudanças e responde |
| `search`   | Executa uma busca                           |
| `status`   | Estado, progresso, contagem e coletor       |
| `rescan`   | Pede uma reconciliação                      |
| `shutdown` | Encerra o serviço residente                 |
| `bench`    | Cronometra buscas repetidas                 |

Há mais dois comandos **experimentais**, só no Windows: `index-lab` cria ou
inspeciona um índice SQLite em disco e `serve-disk-preview` inicia um serviço
separado que o utiliza. Usam socket e diretório de dados próprios e não
substituem o serviço padrão.

## Configuração

O arquivo padrão fica em `~/.diskseek/config.toml`; `~` é a pasta do usuário
atual.

```toml
roots = ["C:/", "D:/"]
excludes = ["**/.git/**", "**/node_modules/**"]
low_priority = true
mft_first = true
native_collector = true
reconcile_interval_secs = 300
```

| Chave                     | Padrão                               | Significado                                       |
| ------------------------- | ------------------------------------ | ------------------------------------------------- |
| `roots`                   | vazio (Windows: discos fixos locais) | Diretórios a indexar                              |
| `excludes`                | `**/.git/**`, `**/node_modules/**`   | Padrões ignorados                                 |
| `snapshot_path`           | `~/.diskseek/index/index.snap`       | Snapshot com slot A/B                             |
| `socket_path`             | `~/.diskseek/diskseek.sock`          | Canal local entre UI, CLI e serviço               |
| `service_record_path`     | `~/.diskseek/changes.log`            | Diário de mudanças fora do snapshot               |
| `state_dir`               | `~/.diskseek/state`                  | Estado de trabalho                                |
| `reconcile_interval_secs` | `300`                                | Intervalo da reconciliação em segundo plano       |
| `poll_interval_secs`      | `2`                                  | Intervalo do coletor de reserva                   |
| `low_priority`            | `true`                               | Coloca o scan no modo de segundo plano do Windows |
| `mft_first`               | `true`                               | Preferir a tabela mestra de arquivos NTFS         |
| `native_collector`        | `true`                               | Usar notificações nativas do sistema              |
| `index_extra_fields`      | `false`                              | Guardar tamanho e data de modificação             |
| `default_limit`           | `100`                                | Resultados por página                             |

Use `--config <caminho>` para outro arquivo e `--socket <caminho>` para apenas
se conectar a um serviço existente.

## Como o índice fica atualizado

O primeiro scan prefere a **tabela mestra de arquivos** do Windows (a lista de
nomes que o NTFS já mantém). Os atributos são lidos em lote por diretório, e a
leitura de diretórios é concorrente por níveis. Só o volume que não pode ser
lido assim cai para a travessia de diretórios.

Depois, cada volume NTFS tem seu próprio **diário de mudanças**. Se o diário
está intacto, só as diferenças são reproduzidas; se ele quebrou, o disco mudou
ou há uma mudança inexplicável, apenas as raízes daquele volume são reescaneadas.
A posição do diário fica no mesmo snapshot do índice. No macOS usam-se eventos
do sistema de arquivos; no Linux, pontos de montagem. `status` informa o modo
real por `collector_mode` e `degraded_reason`.

No Windows o executável pede `highestAvailable`. Com permissões suficientes lê
a tabela mestra; um usuário padrão cai na travessia de diretórios.
`elevated` em `status` mostra o estado real das permissões.

## Estado e erros

| Campo ou código       | Significado                                              |
| --------------------- | -------------------------------------------------------- |
| `state`               | `building`, `catching_up`, `ready`, `degraded`, `failed` |
| `fresh`               | Se o índice alcançou as notificações de mudança          |
| `progress`            | Etapa atual e porcentagem com duas casas                 |
| `file_count`          | Objetos indexados, atualizado a partir do índice vivo    |
| `SERVICE_NOT_RUNNING` | Não há serviço residente no canal                        |
| `INDEX_BUILDING`      | O primeiro índice ainda não está pronto                  |
| `NEED_FULL_RESCAN`    | O diário já não prova uma atualização segura             |

Mais detalhes em [Notas de interface](../接口说明.md).

## App desktop para Windows

A janela tem campo de busca, tabela de resultados e barra de status. A tabela
suporta paginação, ordenação por coluna, filtro de tipo (todos / arquivos /
pastas) e menu de contexto para abrir ou copiar um caminho. A contagem na barra
de status muda sem recarregar a tabela, então a rolagem e a seleção sobrevivem
às atualizações do índice.

Para rodar do código-fonte:

```powershell
cargo run --manifest-path .\ui\Cargo.toml --locked
```

A UI é um crate separado (`ui/`) que liga a mesma biblioteca `diskseek` da CLI.
Depende de `gpui-kit` 0.12.0.

## Compilar do código-fonte

| Necessário | Versão                                   |
| ---------- | ---------------------------------------- |
| Rust       | edition 2024 (toolchain stable)          |
| Windows    | Ferramentas de build MSVC para CLI e UI  |
| CMake      | Apenas para dependências incluídas na UI |

```powershell
cargo build --release --locked
cargo build --release --locked --manifest-path .\ui\Cargo.toml
cargo test --release --locked
```

Builds offline e regras de dependência em [Guia de build e contribuição](../构建与贡献.md).

## Desempenho medido

Build release do Windows, mesma máquina, `C:` em SSD. O modo padrão evita
atrapalhar o trabalho em primeiro plano; desligar `low_priority` roda em
velocidade máxima.

| Escopo            | Objetos | Padrão | `low_priority = false` |
| ----------------- | ------- | ------ | ---------------------- |
| Pasta pessoal `~` | 1,711 M | 53,0 s | 26,6 s                 |
| `C:/` inteiro     | 2,450 M | 89,9 s | 33,4 s                 |

Com `low_priority = true`, a fila média de disco do sistema durante o scan foi
0,17, contra 0,50 em prioridade normal e 0,00 em repouso. São números do
primeiro scan; com o diário intacto, a atualização após reiniciar é bem mais
curta.

## Estrutura do projeto

```
src/
  core/       JSON, regex, progresso, erros, socket local
  config/     configuração e diretório de dados
  scan/       scan, registros de mudança, coletores, grupos por volume
  index/      índice em memória, snapshot, índice em disco
  platform/   código específico de Windows / macOS / Linux
  serve/      serviço residente e prévia do índice em disco
  main.rs     CLI
ui/           app desktop para Windows
docs/         guia de build e notas de interface
```

## Documentação

- [Guia de build e contribuição](../构建与贡献.md) — ambiente, build offline, benchmarks, aceitação
- [Notas de interface](../接口说明.md) — configuração, progresso, comandos do dia a dia

## Licença

Licença dupla [Apache-2.0](../../LICENSE-APACHE) ou [MIT](../../LICENSE-MIT).
