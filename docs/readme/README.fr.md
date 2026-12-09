# diskseek

Outil autonome d'indexation et de recherche de noms de fichiers sur tout le disque.

[![Version](https://img.shields.io/badge/version-0.1.1-blue.svg)](../../VERSION) [![Rust](https://img.shields.io/badge/rust-2024-orange.svg)](../../Cargo.toml) [![License](https://img.shields.io/badge/license-MIT%20or%20Apache--2.0-green.svg)]

[English](../../README.md) | [中文](README.zh-CN.md) | [日本語](README.ja.md) | [한국어](README.ko.md) | [Español](README.es.md) | **Français** | [Deutsch](README.de.md) | [Русский](README.ru.md) | [Português (BR)](README.pt-BR.md)

```powershell
diskseek search --text readme
```

## Fonctionnalités

- **Double-clic et c'est parti** — Un seul exe Windows réutilise ou démarre le service d'index, et la fenêtre suit le thème clair/sombre du système.
- **Résultats pendant la saisie** — Résultats paginés, tri par colonne, filtre de type et menu contextuel pour ouvrir ou copier un chemin.
- **Tous les disques dans une liste** — Tous les volumes configurés partagent un index ; Windows couvre les disques fixes locaux par défaut.
- **CLI et scripts inclus** — Sept actions : build, serve, search, status, rescan, shutdown et bench, sur le même canal local.
- **État honnête** — Progression à deux décimales, compteur en direct, mode de collecte, raison de dégradation et élévation dans `status`.
- **Open source et compilable** — MIT / Apache-2.0, l'app et la CLI partagent la même base de code ; CLI et service couvrent Windows, macOS et Linux, l'app de bureau est Windows pour l'instant.
- **Noms uniquement** — Le contenu des fichiers n'est jamais lu ; ce n'est pas une recherche plein texte.

## Démarrage rapide

Sous Windows, double-cliquez sur `diskseek-ui.exe`. Il réutilise un service
existant ou en lance un en arrière-plan. Vous pouvez saisir un mot-clé pendant
la construction du premier index ; les résultats apparaissent à la fin. La
fenêtre suit le thème clair/sombre de Windows sans redémarrage. Fermer la
fenêtre n'arrête pas le service.

En terminal :

```powershell
diskseek build --root C:/
diskseek serve
diskseek search --text readme
```

`build` écrit le premier index, `serve` le maintient à jour et répond, `search`
se connecte au service. Sans service, `search` renvoie `SERVICE_NOT_RUNNING`
plutôt que des données périmées silencieusement.

## Les sept actions

| Action     | Rôle                                               |
| ---------- | -------------------------------------------------- |
| `build`    | Parcourt les racines et écrit un instantané        |
| `serve`    | Reste en veille, surveille les changements, répond |
| `search`   | Exécute une recherche                              |
| `status`   | État, progression, compte, mode de collecte        |
| `rescan`   | Demande une réconciliation                         |
| `shutdown` | Arrête le service résident                         |
| `bench`    | Chronomètre des recherches répétées                |

Deux commandes **expérimentales** supplémentaires, Windows uniquement :
`index-lab` crée ou inspecte un index SQLite sur disque, et
`serve-disk-preview` lance un service séparé qui l'utilise. Elles ont leur
propre socket et répertoire de données et ne remplacent pas le service par défaut.

## Configuration

Le fichier par défaut est `~/.diskseek/config.toml` ; `~` désigne le dossier
personnel de l'utilisateur courant.

```toml
roots = ["C:/", "D:/"]
excludes = ["**/.git/**", "**/node_modules/**"]
low_priority = true
mft_first = true
native_collector = true
reconcile_interval_secs = 300
```

| Clé                       | Par défaut                            | Signification                                     |
| ------------------------- | ------------------------------------- | ------------------------------------------------- |
| `roots`                   | vide (Windows : disques fixes locaux) | Dossiers à indexer                                |
| `excludes`                | `**/.git/**`, `**/node_modules/**`    | Motifs ignorés                                    |
| `snapshot_path`           | `~/.diskseek/index/index.snap`        | Instantané avec emplacement A/B                   |
| `socket_path`             | `~/.diskseek/diskseek.sock`           | Canal local entre UI, CLI et service              |
| `service_record_path`     | `~/.diskseek/changes.log`             | Journal des changements hors instantané           |
| `state_dir`               | `~/.diskseek/state`                   | État de travail                                   |
| `reconcile_interval_secs` | `300`                                 | Intervalle de réconciliation en arrière-plan      |
| `poll_interval_secs`      | `2`                                   | Intervalle du collecteur de repli                 |
| `low_priority`            | `true`                                | Place le balayage en mode arrière-plan de Windows |
| `mft_first`               | `true`                                | Préférer la table maîtresse des fichiers NTFS     |
| `native_collector`        | `true`                                | Utiliser les notifications natives                |
| `index_extra_fields`      | `false`                               | Stocker taille et date de modification            |
| `default_limit`           | `100`                                 | Résultats par page                                |

`--config <chemin>` désigne un autre fichier ; `--socket <chemin>` se contente
de se connecter à un service existant.

## Comment l'index reste à jour

Le premier balayage préfère la **table maîtresse des fichiers** de Windows (la
liste de noms que NTFS maintient déjà). Les attributs sont lus par lots pour
chaque dossier, et la lecture des dossiers est concurrente par niveaux. Seul le
volume illisible ainsi retombe sur un parcours de dossiers.

Ensuite, chaque volume NTFS possède son **journal des changements**. Si le
journal est intact, on ne rejoue que les différences ; s'il est rompu, si le
disque a changé ou si un changement est inexplicable, seules les racines de ce
volume sont reparcourues. La position du journal est stockée dans le même
instantané que l'index. macOS utilise les événements du système de fichiers,
Linux surveille les points de montage. `status` indique le mode réel via
`collector_mode` et `degraded_reason`.

Sous Windows, l'exécutable demande `highestAvailable`. Avec les droits
suffisants il lit la table maîtresse ; un utilisateur standard retombe sur le
parcours de dossiers. `elevated` dans `status` indique l'état réel des droits.

## État et erreurs

| Champ ou code         | Signification                                            |
| --------------------- | -------------------------------------------------------- |
| `state`               | `building`, `catching_up`, `ready`, `degraded`, `failed` |
| `fresh`               | L'index a rattrapé les notifications                     |
| `progress`            | Étape courante et pourcentage à deux décimales           |
| `file_count`          | Nombre d'objets, rafraîchi depuis l'index vivant         |
| `SERVICE_NOT_RUNNING` | Aucun service résident sur le canal                      |
| `INDEX_BUILDING`      | Le premier index n'est pas prêt                          |
| `NEED_FULL_RESCAN`    | Le journal ne peut plus garantir un rattrapage sûr       |

Détails dans [Notes d'interface](../接口说明.md).

## Application de bureau Windows

La fenêtre comporte un champ de recherche, un tableau de résultats et une
barre d'état. Le tableau gère la pagination, le tri par colonne, le filtre de
type (tout / fichiers / dossiers) et un menu contextuel pour ouvrir ou copier un
chemin. Le compteur de la barre d'état se met à jour sans recharger le tableau :
le défilement et la sélection survivent aux mises à jour de l'index.

Depuis les sources :

```powershell
cargo run --manifest-path .\ui\Cargo.toml --locked
```

L'UI est une crate séparée (`ui/`) liée à la même bibliothèque `diskseek` que la
CLI. Elle dépend de `gpui-kit` 0.12.0.

## Compiler depuis les sources

| Requis  | Version                                            |
| ------- | -------------------------------------------------- |
| Rust    | edition 2024 (toolchain stable)                    |
| Windows | Outils de build MSVC pour la CLI et l'UI           |
| CMake   | Uniquement pour les dépendances fournies avec l'UI |

```powershell
cargo build --release --locked
cargo build --release --locked --manifest-path .\ui\Cargo.toml
cargo test --release --locked
```

Les builds hors ligne et les règles de dépendances sont dans
[Guide de build et contribution](../构建与贡献.md).

## Performances mesurées

Build release Windows, même machine, `C:` sur SSD. Le mode par défaut évite de
gêner le travail au premier plan ; désactiver `low_priority` tourne à pleine
vitesse.

| Portée                | Objets  | Par défaut | `low_priority = false` |
| --------------------- | ------- | ---------- | ---------------------- |
| Dossier personnel `~` | 1,711 M | 53,0 s     | 26,6 s                 |
| `C:/` entier          | 2,450 M | 89,9 s     | 33,4 s                 |

Avec `low_priority = true`, la file d'attente disque moyenne pendant le
balayage était de 0,17, contre 0,50 en priorité normale et 0,00 au repos. Ce
sont des chiffres de premier balayage ; avec un journal intact, le rattrapage
après redémarrage est bien plus court.

## Structure du projet

```
src/
  core/       JSON, regex, progression, erreurs, socket local
  config/     configuration et répertoire de données
  scan/       balayage, enregistrements de changement, collecteurs, volumes
  index/      index mémoire, instantané, index sur disque
  platform/   code spécifique Windows / macOS / Linux
  serve/      service résident et aperçu de l'index disque
  main.rs     CLI
ui/           application de bureau Windows
docs/         guide de build et notes d'interface
```

## Documentation

- [Guide de build et contribution](../构建与贡献.md) — environnement, build hors ligne, benchmarks, validation
- [Notes d'interface](../接口说明.md) — configuration, progression, commandes courantes

## Licence

Double licence [Apache-2.0](../../LICENSE-APACHE) ou [MIT](../../LICENSE-MIT).
