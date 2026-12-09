# diskseek

ディスク全体のファイル名を索引・検索する独立したツールです。

[![Version](https://img.shields.io/badge/version-0.1.1-blue.svg)](../../VERSION) [![Rust](https://img.shields.io/badge/rust-2024-orange.svg)](../../Cargo.toml) [![License](https://img.shields.io/badge/license-MIT%20or%20Apache--2.0-green.svg)]

[English](../../README.md) | [中文](README.zh-CN.md) | **日本語** | [한국어](README.ko.md) | [Español](README.es.md) | [Français](README.fr.md) | [Deutsch](README.de.md) | [Русский](README.ru.md) | [Português (BR)](README.pt-BR.md)

```powershell
diskseek search --text readme
```

## 特長

- **ダブルクリックで検索** — Windows の単一 exe が索引サービスを再利用または起動し、ウィンドウはシステムのライト／ダークテーマに追従します。
- **入力しながら結果** — ページ単位の結果、列ソート、種別フィルタ、右クリックで開く・パスコピーに対応します。
- **全ドライブを一覧に** — 設定済みの全ボリュームが 1 つのインデックスを共有し、Windows 既定では固定ディスクを対象にします。
- **CLI とスクリプトでも** — 構築・常駐・検索・状態・再スキャン・停止・計測の 7 動作が同じローカルソケットで使えます。
- **状態をそのまま表示** — 小数 2 桁の進捗、リアルタイムの件数、採取方式・降格理由・権限状態を `status` で返します。
- **オープンソースでビルド可能** — MIT / Apache-2.0。アプリと CLI は同一コードベースで、CLI とサービスは Windows / macOS / Linux、デスクトップアプリは当面 Windows です。
- **名前だけを検索** — ファイルの中身は読まず、全文検索ではありません。

## クイックスタート

Windows では `diskseek-ui.exe` をダブルクリックします。起動中の索引サービスがあれば再利用し、なければバックグラウンドで起動します。初回構築中でもキーワードを入力でき、完了すると結果が表示されます。ウィンドウは Windows のライト／ダークテーマに追従し、再起動は不要です。ウィンドウを閉じてもサービスは残ります。

ターミナルから使う場合：

```powershell
diskseek build --root C:/
diskseek serve
diskseek search --text readme
```

`build` が初回インデックスを書き、`serve` が鮮度維持と応答を行い、`search` が稼働中のサービスに接続します。サービスが無い場合、`search` は古い結果を黙って返さず `SERVICE_NOT_RUNNING` を返します。

## 7 つのアクション

| アクション | 内容                                   |
| ---------- | -------------------------------------- |
| `build`    | ルートを走査してスナップショットを書く |
| `serve`    | 常駐して変更を監視し応答する           |
| `search`   | 1 回検索する                           |
| `status`   | 状態・進捗・件数・採取方式を返す       |
| `rescan`   | 再スキャンを要求する                   |
| `shutdown` | 常駐サービスを停止する                 |
| `bench`    | 繰り返し検索を計測する                 |

Windows 限定の**実験的**コマンドがもう 2 つあります。`index-lab` はディスク上の SQLite インデックスを作成・検査し、`serve-disk-preview` はそれを使う独立サービスを起動します。専用ソケットとデータディレクトリを使い、既定のサービスは置き換えません。

## 設定

既定ファイルは `~/.diskseek/config.toml` です。`~` は現在のユーザーのホームを指します。

```toml
roots = ["C:/", "D:/"]
excludes = ["**/.git/**", "**/node_modules/**"]
low_priority = true
mft_first = true
native_collector = true
reconcile_interval_secs = 300
```

| 項目                      | 既定値                             | 意味                                               |
| ------------------------- | ---------------------------------- | -------------------------------------------------- |
| `roots`                   | 空（Windows は固定ディスク）       | 索引対象ディレクトリ                               |
| `excludes`                | `**/.git/**`, `**/node_modules/**` | 除外パターン                                       |
| `snapshot_path`           | `~/.diskseek/index/index.snap`     | A/B スロット付きスナップショット                   |
| `socket_path`             | `~/.diskseek/diskseek.sock`        | UI・CLI・サービス間のローカルソケット              |
| `service_record_path`     | `~/.diskseek/changes.log`          | スナップショット外の変更ログ                       |
| `state_dir`               | `~/.diskseek/state`                | 作業状態                                           |
| `reconcile_interval_secs` | `300`                              | バックグラウンド再スキャン間隔                     |
| `poll_interval_secs`      | `2`                                | フォールバック採取のポーリング間隔                 |
| `low_priority`            | `true`                             | スキャンを Windows バックグラウンドモードに        |
| `mft_first`               | `true`                             | 初回スキャンで NTFS マスターファイルテーブルを優先 |
| `native_collector`        | `true`                             | OS の変更通知を使う                                |
| `index_extra_fields`      | `false`                            | サイズと更新時刻も保存                             |
| `default_limit`           | `100`                              | 1 ページの件数                                     |

`--config <path>` で別ファイルを指定し、`--socket <path>` を明示すると既存サービスに接続するだけで起動しません。

## インデックスの鮮度維持

初回スキャンは Windows の**マスターファイルテーブル**（NTFS が持つ名前の一覧）を優先します。属性はディレクトリ単位でまとめて読み、ディレクトリ読み取りは階層ごとに並列化します。読めないボリュームだけがディレクトリ走査にフォールバックします。

その後、NTFS ボリュームごとに**変更ジャーナル**を持ちます。ジャーナルが残っていれば差分だけを再生し、切れた・ディスクが替わった・判断できない変更があれば、そのボリュームのルートだけを再スキャンします。ジャーナル位置はインデックスと同じスナップショットに保存されます。macOS はファイルシステムイベント、Linux はマウントポイント監視です。`status` の `collector_mode` と `degraded_reason` が実際の方式と降格を明かします。

Windows では `highestAvailable` を要求します。権限があればマスターファイルテーブルを読み、標準ユーザーなら走査に退きます。`status` の `elevated` は実際の権限状態を返します。

## 状態とエラー

| 項目                  | 意味                                                         |
| --------------------- | ------------------------------------------------------------ |
| `state`               | `building` / `catching_up` / `ready` / `degraded` / `failed` |
| `fresh`               | 変更通知に追いついたか                                       |
| `progress`            | 現在の段階と小数 2 桁のパーセント                            |
| `file_count`          | 実インデックスから更新されるオブジェクト数                   |
| `SERVICE_NOT_RUNNING` | ローカルソケットに常駐サービスが無い                         |
| `INDEX_BUILDING`      | 初回インデックスが未完成                                     |
| `NEED_FULL_RESCAN`    | ジャーナルでは安全な追いつきを証明できない                   |

詳細は [インターフェース説明](../接口说明.md)。

## Windows デスクトップアプリ

検索欄、結果テーブル、ステータスバーで構成されます。テーブルはページング、列ソート、種別フィルタ（すべて／ファイル／フォルダ）、右クリックで開く・パスコピーに対応します。ステータスバーの件数はテーブルを再読み込みせずに更新されるため、スクロール位置と選択行は索引更新で失われません。

ソースから起動：

```powershell
cargo run --manifest-path .\ui\Cargo.toml --locked
```

UI は独立した `ui/` crate で、CLI と同じ `diskseek` ライブラリにリンクします。`gpui-kit` 0.12.0 に依存します。

## ソースからビルド

| 必要なもの | バージョン                       |
| ---------- | -------------------------------- |
| Rust       | edition 2024（stable）           |
| Windows    | CLI と UI 用の MSVC ビルドツール |
| CMake      | UI 同梱依存のみ                  |

```powershell
cargo build --release --locked
cargo build --release --locked --manifest-path .\ui\Cargo.toml
cargo test --release --locked
```

オフラインビルドと依存ルールは [ビルドと貢献](../构建与贡献.md)。

## 実測性能

Windows リリースビルド、同一マシン、`C:` は SSD。既定はフォアグラウンド作業を邪魔せず、`low_priority` を切ると全速で動きます。

| 範囲       | 件数     | 既定    | `low_priority = false` |
| ---------- | -------- | ------- | ---------------------- |
| ホーム `~` | 171.1 万 | 53.0 秒 | 26.6 秒                |
| `C:/` 全体 | 245.0 万 | 89.9 秒 | 33.4 秒                |

`low_priority = true` のとき、スキャン中のシステムディスクキュー長は平均 0.17（通常優先度 0.50、アイドル 0.00）。これらは初回スキャンの値で、ジャーナルが残っていれば再起動後の追いつきはずっと短くなります。

## プロジェクト構成

```
src/
  core/       JSON、正規表現、進捗、エラー、ローカルソケット
  config/     設定とデータディレクトリ
  scan/       スキャン、変更記録、採取器、ボリューム分け
  index/      メモリインデックス、スナップショット、ディスクインデックス
  platform/   Windows / macOS / Linux 固有コード
  serve/      常駐サービスとディスクインデックスプレビュー
  main.rs     CLI
ui/           Windows デスクトップアプリ
docs/        ビルドガイドとインターフェース説明
```

## ドキュメント

- [ビルドと貢献](../构建与贡献.md) — 環境、オフラインビルド、ベンチマーク、検収
- [インターフェース説明](../接口说明.md) — 設定、進捗、日常コマンド

## ライセンス

[Apache-2.0](../../LICENSE-APACHE) と [MIT](../../LICENSE-MIT) のデュアルライセンス。
