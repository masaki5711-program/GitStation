# forge-agent

エージェントの部品（計画 16、ADR-0032）の **純粋な** 処理: `part.toml` と `.gitstation/agent.lock.json` の解析と lint、並びによらない要約、
Ed25519 の署名の確かめ、フック・設定・MCP の静的な検査。I/O・時計・DB・非同期の実行時を使わない（バイトを受け取り、値を返す。`tests/purity.rs`）。
契約 9 の層は `forge-core → forge-agent → forge-ci`。`gstn`（`gstn agent verify`）が使い、A5 から `forge-marketplace`（公開）、A7 から
`forge/agent-lock` が同じ関数を使う。

| 公開の API | 中身 |
|---|---|
| `parse_part(&[TreeEntry]) -> Result<Part, Vec<Problem>>` | 部品のディレクトリ（`part.toml` と中身）の lint と要約。置き場所は `.claude/**`・`CLAUDE.md`・`.mcp.json`（mcp の部品だけ）。symlink・宣言していないファイル・200 ファイル超・1 MiB 超を断る（FG-AGENT-0001） |
| `check_install_path(&str)` / `is_managed_path(&str)` / `is_per_checkout_path(&str)` / `case_key(&str)` | 置き場所の判定（ASCII・決まった綴り）と、lock が管理する範囲（大文字・小文字を区別しない。人ごとのファイルは git が追跡していないときだけ除く） |
| `digest(&Manifest, &[(path, sha256)]) -> Digest` | 要約（`sha256:<hex>`）。ファイルの並びによらない。形は `src/digest.rs` の docs |
| `verify_signature(&KeyRing, kid, &Digest, sig)` | Ed25519（`ring`）。知らない kid は FG-AGENT-0003、失効した鍵・合わない署名は FG-AGENT-0002 |
| `sign_digest(&seed, &Digest)` / `public_key_from_seed` | 公開（A5）と試験のための署名。種は呼び出し側から出ない |
| `SignatureDomain` / `verify_signature_in` / `sign_digest_in` | 署名する文の前置き（領域）つきの確かめと署名（計画 21 E1、ADR-0041 §4）。`verify_signature` / `sign_digest` は `SignatureDomain::AGENT_PART`（A1 と同じ文）。他の領域の署名は部品として通らない。`sign_digest_in` は種類ごとの包み（`sign_digest`・`forge_edge::sign_manifest`）だけが呼ぶ（`clippy.toml`） |
| `KeyRing::parse(bytes)` | 公開鍵の一覧 `{"keys":[{"kid","public_key","created_at","retired_at","revoked_at"}]}` |
| `scan(&Part, &ScanPolicy) -> Vec<Problem>` | 静的な検査（ADR-0032 Amendment 2026-11-14）。宣言していない `exec`・`network`・`permissions`・`fs-write`、settings.json の許可の一覧に無い鍵、`node <部品のスクリプト>` の形でないフックのコマンド、見通せないコード（`dynamic_code`、宣言しても断る）は FG-AGENT-0005、許可の一覧に無い MCP のホストは FG-AGENT-0013 |
| `Lock::parse(bytes)` / `verify_lock(&Lock, &KeyRing, &tree)` | lock と作業ツリー（管理するファイルの path → バイト）。ファイルの SHA-256 → 要約 → 署名の鎖。不一致は FG-AGENT-0007 |
| `compile(&CompileInput) -> Result<Compiled, Vec<Problem>>`（A7） | ビルダーの生成。部品ごとに要約・署名を確かめ、アダプター 1 つ・`requires` の範囲・パスのぶつかりを見て、管理するファイルと lock のバイト列を作る（決定的）。`.claude/settings.json`・`.mcp.json` は slug の順にまとめ、lock に元の文 `content` を入れる。選べないものは FG-AGENT-0008 |
| `NO_PROJECT` / `export_zip(&Compiled)` / `read_export_zip(bytes)` / `write_zip` / `crc32`（計画 16 §11.3 P2） | プロジェクトなしの build（lock に `project_id` を書かない）と、その決まったバイト列の格納 ZIP（パスの順・時刻 0・0644・拡張なし）。読み手は厳密で、合わなければ FG-AGENT-0007 `export_invalid`（2000 ファイル・32 MiB まで） |
| `plan_install(&export, &present) -> Result<InstallPlan, Vec<Problem>>`（P2） | `gstn agent install` が書く前に決めること: 今の lock が管理し、入れた後に変えていないファイルだけ上書き・削除。ほかとぶつかれば全部を断る（FG-AGENT-0022 `unmanaged_target`・`locally_modified`・`lock_unreadable`）。コミット済みの lock は入力であって証明ではない: 入れる場所の外の項目や確かめられない digest は `lock_unreadable` で、上書きも削除もしない |
| `recommend(&[CatalogVersion], adapter, current)`（A7） | 規則だけの推薦: ベースモデル、lock の部品、`requires` をたどった最新の stable |
| `Version` / `Range` / `split_require` | `requires` の版と範囲（`^`・`~`・`=`・比較・`*`） |
| `worst(&[Problem])` | 終了コードに使う、いちばん重い問題（0002 → 0003 → 0005 → 0013 → 0007 → 0001） |

`Problem` は `code`（登録したコード）、`reason`（安定した snake_case）、`subject`（パス・ホスト・kid。ファイルの中身は入れない）。

## 持つエラーコード

| コード | 名前 | Runbook |
|---|---|---|
| FG-AGENT-0001 | PartManifestInvalid | — |
| FG-AGENT-0002 | PartSignatureInvalid（alert） | `agent-supply-chain` |
| FG-AGENT-0003 | SigningKeyUnavailable（alert） | `agent-signing-key` |
| FG-AGENT-0005 | PartCapabilityUndeclared | — |
| FG-AGENT-0007 | AgentLockMismatch | `agent-lock` |
| FG-AGENT-0008 | SelectionUnresolved | — |
| FG-AGENT-0013 | McpEndpointNotAllowed | — |
| FG-AGENT-0022 | InstallTargetConflict | — |

## 試験

`cargo nextest run -p forge-agent`（`src/tests.rs`: 計画 16 A1 の `manifest_rejects_path_outside_claude_dir`・`digest_is_independent_of_file_order`・
`verify_rejects_one_byte_change`・`scan_flags_undeclared_child_process`・`mcp_external_host_rejected` ほか。`tests/purity.rs`: 依存）。
`gstn agent verify` の通しの試験は `crates/forge-client/tests/agent.rs`。A7 の `src/compile_tests.rs`: `compile_is_deterministic`・
`lock_check_fails_on_hand_edited_hook`・`compile_refuses_conflicting_paths` ほか。
