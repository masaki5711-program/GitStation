# Architecture Decision Records

設計判断の記録。新しい ADR は `template.md` をもとに、番号を 1 つ進めて作る。

| ADR | Title | Status | Date |
|-----|-------|--------|------|
| [0001](0001-process-model-events-and-crate-layout.md) | プロセス構成、ドメインイベント、クレートの依存の向き | accepted | 2026-10-26 |
| [0002](0002-postgresql-in-development.md) | 開発環境も PostgreSQL にする（SQLite は使わない） | accepted | 2026-10-26 |
| [0003](0003-llm-verification-as-advisory-checks.md) | ローカル LLM による検証は Checks API の「助言」チェックとして出す | accepted | 2026-10-26 |
| [0004](0004-repository-kinds-and-spec-driven-development.md) | リポジトリの種類（spec / system）と仕様駆動開発 | accepted（種類の部分は 0023 が置き換え） | 2026-10-26 |
| [0005](0005-kanflow-integration-event-feed-and-act-as.md) | kanflow 連携 — 汎用の作業項目プロバイダ、イベントの履歴 API、代理実行 | accepted（代理実行の詳細は 0025） | 2026-10-26 |
| [0006](0006-merge-safety-and-pipeline-diagnosis.md) | main を壊さない仕組みと、機械が読めるパイプラインの診断 | accepted | 2026-10-26 |
| [0007](0007-drive-upload-pack-receive-pack-directly.md) | Smart HTTP は upload-pack / receive-pack を直接起動する | accepted | 2026-10-26 |
| [0008](0008-protected-refs-pre-receive-with-policy-snapshot.md) | 保護ブランチの判定 — 事前の検査と pre-receive フック | accepted | 2026-10-26 |
| [0009](0009-storage-paths-from-repository-id.md) | リポジトリの保存先はリポジトリ ID だけから決める | accepted | 2026-10-26 |
| [0010](0010-authz-model-and-route-registry.md) | 認可のモデルとルートの登録の仕組み | accepted | 2026-10-26 |
| [0011](0011-test-database-strategy.md) | テスト用の DB — docker compose の PostgreSQL とテストごとの新しい DB | accepted | 2026-10-26 |
| [0012](0012-outbox-gap-free-sequencer.md) | Outbox のイベントに欠番のない順序番号を付ける | accepted | 2026-10-26 |
| [0013](0013-configuration-layers-and-secret-files.md) | 設定の層（ファイル → 環境変数 → フラグ）と、秘密情報をファイルで渡すこと | accepted | 2026-10-26 |
| [0014](0014-migration-policy.md) | マイグレーションの方針 — 明示的に適用し、起動時に検査し、前に向かってだけ直す | accepted | 2026-10-26 |
| [0015](0015-url-and-namespace-scheme.md) | URL と名前空間の設計 — GitHub の語彙を `/-/` の後ろに置き、入れ子のグループと両立させる | accepted | 2026-10-27 |
| [0016](0016-domain-events-outbox-and-audit-log.md) | ドメインイベントの Outbox、カーソル方式のイベントの履歴、監査ログ | accepted | 2026-10-27 |
| [0017](0017-local-ai-autofix-loop.md) | ローカル LLM による MR の自動修正ループと、kanflow からの承認・マージ | accepted（代理の部分は 0025 が具体化） | 2026-10-28 |
| [0018](0018-db-roles-append-only-and-audit-sealing.md) | DB のロール、追記のみの強制、監査ログの封印 | accepted | 2026-10-27 |
| [0019](0019-personal-access-tokens-and-authentication.md) | 個人用アクセストークンと認証、無効化のガード | accepted（2026-11-02 改訂: §8 の例外に `forge backup` / `forge restore`。2026-11-09 Addendum O1） | 2026-10-29 |
| [0020](0020-gstn-client-crate-and-credential-storage.md) | クライアント `gstn` のクレートの置き方と、トークンの保管 | accepted | 2026-11-01 |
| [0021](0021-oidc-keycloak-login-and-web-sessions.md) | OIDC（Keycloak）のログインと Web のセッション | accepted | 2026-11-01 |
| [0022](0022-web-ui-foundation-react-typescript-embedded.md) | Web の画面の土台（React + TypeScript、埋め込みの配信） | accepted | 2026-11-01 |
| [0023](0023-drop-repository-kinds-and-document-portal.md) | リポジトリの種類（spec / system）と文書ポータルをやめる | accepted | 2026-11-01 |
| [0024](0024-merge-requests-merge-execution-and-checks.md) | MR の持ち方、マージの実行、マージの条件と Checks API | accepted | 2026-11-02 |
| [0025](0025-act-as-delegated-actions-for-the-pm-integration.md) | 代理実行（act-as）— PM ツール（kanflow）が本人として行う操作 | accepted（2026-11-09、必須レビュー 2 件で CRITICAL / HIGH なし） | 2026-11-05 |
| [0026](0026-document-format-doctypes-and-forge-doc.md) | 文書の形式、文書の型の定義、解析のクレート `forge-doc` | proposed（accepted は計画 13 段 1 の試しの後） | 2026-11-09 |
| [0027](0027-document-concurrent-editing.md) | 文書の同時の編集 — 改訂は文書ごとに 1 つ、期限つきの編集の宣言 | proposed | 2026-11-09 |
| [0028](0028-document-e-approval-and-phases.md) | 文書の電子の承認と、リポジトリごとの承認のフェーズ | proposed（品質保証の部門の確認も条件） | 2026-11-09 |
| [0029](0029-ci-principals-runner-and-job-tokens.md) | CI の主体 — Runner と Job の資格情報、CI の信頼の境界 | proposed（accepted は C0 のレビューの後） | 2026-11-10 |
| [0030](0030-merge-queue.md) | マージキュー — ターゲットごとの列、まとめて試すマージ結果、失敗の二分 | proposed（accepted は C8 のレビューの後） | 2026-11-12 |
| [0031](0031-deploy-over-ssh.md) | デプロイ — forge の worker から SSH、固定した host key、prod は人の承認 | proposed（accepted は C11 のレビューの後） | 2026-11-13 |
| [0032](0032-agent-parts-format-digest-and-signature.md) | エージェントの部品の形、要約、署名と手元の確かめ（`forge-agent`、計画 16 A1） | proposed（accepted は A1 のレビューの後） | 2026-11-13 |
| [0033](0033-git-over-ssh.md) | SSH の git 転送 — `forge serve` の中の SSH サーバー、Smart HTTP の経路への橋渡し | proposed（accepted は C13 のレビューの後） | 2026-11-13 |
| [0034](0034-ai-eval-check.md) | AI の評価のチェック `forge/ai-eval` — ベンチの報告の形、基準との比較、宣言したパイプラインだけ | proposed（accepted は P17-2 のレビューの後） | 2026-11-14 |
| [0035](0035-ai-asset-lint.md) | AI 資産の lint と `forge/risk` の 2 つの規則、プロジェクトの設定 `ai_assets.enabled` | proposed（accepted は P17-3 のレビューの後） | 2026-11-15 |
| [0036](0036-pfs-portal-widgets-and-news.md) | PFS ポータルのホームのウィジェットと新着 — ポータルの資格情報 `PortalWidgetRead`、ニュースの outbox | proposed（accepted は `feat/web-portal-widgets` のレビューの後） | 2026-11-17 |
| [0037](0037-merge-path-throughput.md) | マージ経路のスループット — イベントで起こす待ち、プロセス内の文書の列車、変更パスを見た再計算 | proposed（accepted は計画 18 の S1〜S4 のレビューと負荷試験の後） | 2026-11-17 |
| [0038](0038-org-based-access-and-approval.md) | 部・課・職位によるアクセス制限と承認 — 組織の台帳の写し、組織による所属（上限 Developer）、承認者の指定、確かめられないときは閉じる | proposed（PFS 側の前提と利用者の確認の後に accepted） | 2026-11-20 |
| [0039](0039-local-llm-gateway.md) | ローカル LLM のゲートウェイ — `forge-core::llm` の契約、`forge-llm` の列と調停、データの境界、助言の見せ方。**Amendment 2026-12-03**: 一番下の段 `Idle`（昇格しない、空きの判定、占有の割合と 1 日の予算） | proposed（accepted は計画 19 の L5-1〜L5-3 のレビューの後） | 2026-11-23 |
| [0040](0040-knowledge-wiki-notes-search.md) | ナレッジ — Wiki は結び付けた普通のプロジェクト、ノートは自分の非公開プロジェクト、検索はアプリ側の 2-gram と `tsvector` | proposed（accepted は K1〜K3 のレビューの後） | 2026-11-23 |
| [0041](0041-edge-manifest-signature-waves-and-windows.md) | エッジのリリースのマニフェスト・署名の領域・波・停止の判定・保守の時間帯（`forge-edge`、計画 21 E1。0039 は計画 19 が使用）。**Amendment 2026-11-25**: 機器・展開は設定のツール。辞書・設定のスキーマ・ファームウェアは標準の機能とパターンで管理し、封筒は既定では作らない。波・停止・時間帯は退役の候補 | proposed（accepted は E1 のレビューの後） | 2026-11-24 |
| [0042](0042-gstn-one-line-installer.md) | gstn の 1 行インストーラー — 公開のスクリプト `GET /-/gstn/install.ps1`・`install.sh`（`ClientInstallerRead`）、SHA-256 の照合。Amendment 2026-12-07: バイナリ（`ClientDownload`）も公開、トークンを聞かず `gstn setup` がただ 1 つのサインイン | proposed（accepted は `feat/web-gstn-installer` のレビューの後） | 2026-11-30 |
| [0043](0043-content-translation.md) | 内容の翻訳 — 塊ごとの訳の保存（SHA-256 で使い回し、編集で無効）、原文と同じ見える範囲（エージェントには機密を出さない）、既定で訳を出し「機械翻訳 (AI)」の印、訳を判断・通知・ほかの LLM に使わない（計画 23） | proposed（accepted は計画 23 の P1〜P5 のレビューの後） | 2026-12-03 |
| [0044](0044-pc-connection-device-authorization.md) | PC の接続 — ブラウザのループバック（主: 「接続する」1 回、127.0.0.1 / [::1] へ戻す一度だけのコード + PKCE S256）とデバイスコード（予備、RFC 8628）、承認はセッションの本人だけ、PC に結びつけた 2 つのトークン（gstn / Claude Code、90 日）、残り 14 日での置き換え、PC の取り消しで全部を失効、上限 50 に PC のトークンも数える（計画 24） | proposed（accepted は計画 24 の P1〜P2 のレビューの後） | 2026-12-04 |
