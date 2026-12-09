# diskseek

Eigenständiges Werkzeug zur Indexierung und Suche von Dateinamen auf ganzen Platten.

[![Version](https://img.shields.io/badge/version-0.1.1-blue.svg)](../../VERSION) [![Rust](https://img.shields.io/badge/rust-2024-orange.svg)](../../Cargo.toml) [![License](https://img.shields.io/badge/license-MIT%20or%20Apache--2.0-green.svg)]

[English](../../README.md) | [中文](README.zh-CN.md) | [日本語](README.ja.md) | [한국어](README.ko.md) | [Español](README.es.md) | [Français](README.fr.md) | **Deutsch** | [Русский](README.ru.md) | [Português (BR)](README.pt-BR.md)

```powershell
diskseek search --text readme
```

## Funktionen

- **Doppelklick und los** — Eine einzelne Windows-EXE nutzt oder startet den Indexdienst, das Fenster folgt dem hellen/dunklen Systemdesign.
- **Ergebnisse während der Eingabe** — Seitenweise Ergebnisse, Spaltensortierung, Typfilter und Kontextmenü zum Öffnen oder Kopieren eines Pfads.
- **Alle Laufwerke in einer Liste** — Alle konfigurierten Volumes teilen einen Index; Windows deckt standardmäßig lokale Festplatten ab.
- **CLI und Skripte inbegriffen** — Sieben Aktionen: build, serve, search, status, rescan, shutdown und bench, über denselben lokalen Socket.
- **Ehrlicher Status** — Fortschritt mit zwei Dezimalstellen, Live-Objektzahl sowie Kollektormodus, Degradationsgrund und Rechtestatus in `status`.
- **Open source und baubar** — MIT / Apache-2.0, App und CLI teilen eine Codebasis; CLI und Dienst laufen unter Windows, macOS und Linux, die Desktop-App vorerst unter Windows.
- **Nur Namen** — Dateiinhalte werden nie gelesen; keine Volltextsuche.

## Schnellstart

Unter Windows `diskseek-ui.exe` doppelt anklicken. Ein laufender Dienst wird
wiederverwendet, sonst im Hintergrund gestartet. Schon während des ersten
Indexaufbaus kann man tippen; Ergebnisse erscheinen danach. Das Fenster folgt
dem hellen/dunklen Windows-Design ohne Neustart. Das Schließen beendet den
Dienst nicht.

Im Terminal:

```powershell
diskseek build --root C:/
diskseek serve
diskseek search --text readme
```

`build` schreibt den ersten Index, `serve` hält ihn aktuell und antwortet,
`search` verbindet sich mit dem Dienst. Ohne Dienst meldet `search`
`SERVICE_NOT_RUNNING`, statt still veraltete Daten zu liefern.

## Die sieben Aktionen

| Aktion     | Aufgabe                                       |
| ---------- | --------------------------------------------- |
| `build`    | Wurzeln durchlaufen, Snapshot schreiben       |
| `serve`    | Dauerhaft Änderungen überwachen und antworten |
| `search`   | Eine Suche ausführen                          |
| `status`   | Zustand, Fortschritt, Anzahl, Kollektor       |
| `rescan`   | Abgleich anfordern                            |
| `shutdown` | Dienst beenden                                |
| `bench`    | Wiederholte Suchen messen                     |

Zwei weitere **experimentelle** Befehle, nur Windows: `index-lab` erzeugt oder
untersucht einen SQLite-Index auf der Platte, `serve-disk-preview` startet einen
getrennten Dienst dafür. Beide nutzen eigenen Socket und eigenes
Datenverzeichnis und ersetzen nicht den Standarddienst.

## Konfiguration

Standarddatei: `~/.diskseek/config.toml`; `~` ist das Benutzerverzeichnis.

```toml
roots = ["C:/", "D:/"]
excludes = ["**/.git/**", "**/node_modules/**"]
low_priority = true
mft_first = true
native_collector = true
reconcile_interval_secs = 300
```

| Schlüssel                 | Standard                           | Bedeutung                                          |
| ------------------------- | ---------------------------------- | -------------------------------------------------- |
| `roots`                   | leer (Windows: lokale Festplatten) | Zu indexierende Verzeichnisse                      |
| `excludes`                | `**/.git/**`, `**/node_modules/**` | Ausgeschlossene Muster                             |
| `snapshot_path`           | `~/.diskseek/index/index.snap`     | Snapshot mit A/B-Slot                              |
| `socket_path`             | `~/.diskseek/diskseek.sock`        | Lokaler Kanal zwischen UI, CLI und Dienst          |
| `service_record_path`     | `~/.diskseek/changes.log`          | Änderungsprotokoll außerhalb des Snapshots         |
| `state_dir`               | `~/.diskseek/state`                | Arbeitszustand                                     |
| `reconcile_interval_secs` | `300`                              | Intervall des Hintergrundabgleichs                 |
| `poll_interval_secs`      | `2`                                | Intervall des Ersatz-Kollektors                    |
| `low_priority`            | `true`                             | Scan-Threads in Windows-Hintergrundmodus           |
| `mft_first`               | `true`                             | NTFS-Master File Table beim ersten Scan bevorzugen |
| `native_collector`        | `true`                             | Native Änderungsbenachrichtigungen nutzen          |
| `index_extra_fields`      | `false`                            | Größe und Änderungszeit speichern                  |
| `default_limit`           | `100`                              | Ergebnisse pro Seite                               |

`--config <Pfad>` wählt eine andere Datei, `--socket <Pfad>` verbindet nur mit
einem bestehenden Dienst.

## Wie der Index aktuell bleibt

Der erste Scan bevorzugt die **Master File Table** von Windows (die Namensliste,
die NTFS selbst führt). Attribute werden pro Verzeichnis gebündelt gelesen,
Verzeichnisse ebenenweise parallel. Nur ein nicht so lesbares Volume fällt auf
Verzeichnisdurchlauf zurück.

Danach hat jedes NTFS-Volume sein eigenes **Änderungsjournal**. Ist es intakt,
werden nur Änderungen nachgespielt; bei Abriss, Plattentausch oder unauflösbaren
Änderungen werden nur die Wurzeln dieses Volumes neu gescannt. Die
Journalposition liegt im selben Snapshot wie der Index. macOS nutzt
Dateisystem-Ereignisse, Linux überwacht Mountpunkte. `status` nennt den
tatsächlichen Modus über `collector_mode` und `degraded_reason`.

Unter Windows fordert die EXE `highestAvailable` an. Mit Rechten wird die
Master File Table gelesen, sonst der Verzeichnisdurchlauf.
`elevated` in `status` zeigt den tatsächlichen Rechtestatus.

## Status und Fehler

| Feld oder Code        | Bedeutung                                                |
| --------------------- | -------------------------------------------------------- |
| `state`               | `building`, `catching_up`, `ready`, `degraded`, `failed` |
| `fresh`               | Ob der Index die Änderungen eingeholt hat                |
| `progress`            | Aktuelle Phase und Prozent mit zwei Dezimalstellen       |
| `file_count`          | Objektzahl, aus dem live-Index aktualisiert              |
| `SERVICE_NOT_RUNNING` | Kein Dienst auf dem Kanal                                |
| `INDEX_BUILDING`      | Erster Index noch nicht fertig                           |
| `NEED_FULL_RESCAN`    | Journal kann sicheres Aufholen nicht mehr belegen        |

Mehr in [Schnittstellennotizen](../接口说明.md).

## Windows-Desktop-App

Das Fenster besteht aus Suchfeld, Ergebnistabelle und Statusleiste. Die Tabelle unterstützt
Seitenweise, Spaltensortierung, Typfilter (alle / Dateien / Ordner) und ein
Kontextmenü zum Öffnen oder Kopieren des Pfads. Die Objektzahl in der
Statusleiste aktualisiert sich ohne Neuladen der Tabelle, daher bleiben
Scrollposition und Auswahl bei Index-Updates erhalten.

Aus den Quellen starten:

```powershell
cargo run --manifest-path .\ui\Cargo.toml --locked
```

Die UI ist eine eigene Crate (`ui/`), die dieselbe `diskseek`-Bibliothek wie die
CLI nutzt. Sie hängt an `gpui-kit` 0.12.0.

## Aus Quellen bauen

| Nötig   | Version                                 |
| ------- | --------------------------------------- |
| Rust    | edition 2024 (stable Toolchain)         |
| Windows | MSVC-Buildtools für CLI und UI          |
| CMake   | Nur für mitgelieferte UI-Abhängigkeiten |

```powershell
cargo build --release --locked
cargo build --release --locked --manifest-path .\ui\Cargo.toml
cargo test --release --locked
```

Offline-Builds und Abhängigkeitsregeln: [Build- und Beitragsleitfaden](../构建与贡献.md).

## Gemessene Leistung

Windows-Release-Build, gleiche Maschine, `C:` auf SSD. Standard stört die
Vordergrundarbeit nicht, `low_priority = false` läuft mit voller Geschwindigkeit.

| Bereich                 | Objekte | Standard | `low_priority = false` |
| ----------------------- | ------- | -------- | ---------------------- |
| Benutzerverzeichnis `~` | 1,711 M | 53,0 s   | 26,6 s                 |
| Ganzes `C:/`            | 2,450 M | 89,9 s   | 33,4 s                 |

Mit `low_priority = true` lag die mittlere System-Disk-Queue während des Scans
bei 0,17 (normale Priorität 0,50, Leerlauf 0,00). Das sind Werte des ersten
Scans; mit intaktem Journal ist das Aufholen nach einem Neustart viel kürzer.

## Projektstruktur

```
src/
  core/       JSON, Regex, Fortschritt, Fehler, lokaler Socket
  config/     Konfiguration und Datenverzeichnis
  scan/       Scans, Änderungssätze, Kollektoren, Volume-Gruppen
  index/      Speicherindex, Snapshot, Plattenindex
  platform/   Windows-/macOS-/Linux-spezifischer Code
  serve/      Dienst und Plattenindex-Vorschau
  main.rs     CLI
ui/           Windows-Desktop-App
docs/         Build-Anleitung und Schnittstellennotizen
```

## Dokumentation

- [Build- und Beitragsleitfaden](../构建与贡献.md) — Umgebung, Offline-Build, Benchmarks, Abnahme
- [Schnittstellennotizen](../接口说明.md) — Konfiguration, Fortschritt, Alltagsbefehle

## Lizenz

Doppellizenz [Apache-2.0](../../LICENSE-APACHE) oder [MIT](../../LICENSE-MIT).
