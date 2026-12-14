# runbook: v0.14.0 より前の版から上げる時の session の扱い (DR-0041: UUID の id、`<状態の root>/sessions/`、面 = `HYOUI_STATE_DIR`)

- Status: Active
- 対象: v0.14.0 より前の hyoui で起こした session (id が `run-<pid>-<hex>` や名前を付けた id で、socket が状態の root 直下 `~/.local/state/hyoui/<id>.sock` や、その下の dir `~/.local/state/hyoui/<dir>/<id>.sock` にある) が動いている環境を、v0.14.0 以降へ上げる利用者。web gateway (監督者と unit) を同じ版で動かしている場合も含む
- 関連: [DR-0041](../decisions/DR-0041-session-id-uuid-and-tags.md) (決定 4 / 6 / 7)、[DR-0038](../decisions/DR-0038-web-unit-is-a-config-file.md) (監督者と場所の env の固定)、[web-unit-migration-dr-0038.md](./web-unit-migration-dr-0038.md) (web gateway の置き場の移行。v0.9.x の監督者を動かしているなら、先にそちらを済ませる)

例では状態の root を既定の `~/.local/state/hyoui` として書く。`HYOUI_STATE_DIR` や `XDG_STATE_HOME` を設定している環境では、その値に読み替える。

移行は手作業で行う。DR-0041 は自動移行のコードを持たない。

**いま動いている session は移さない** (DR-0041 決定 7)。そのまま動かし続け、終われば消える。socket を動かすものは無いので、古い置き場に symlink を作る手順も無い。この runbook がするのは、新しい版を入れて古い版と並べる間の扱いと、古い版が 1 つも動かなくなった後の片付けである。

## 症状 (この runbook を開く時)

新しい版の `hyoui list` / `hyoui web ...` が stderr に次を出す:

- `<path> has N session socket(s) in the old layout; this hyoui does not read them (sessions now live in <state root>/sessions). ...` (状態の root 直下、その下の dir、`$XDG_RUNTIME_DIR/hyoui` の下)
- `<path> is a session socket whose id is not a UUID (left by an older hyoui); ...` (`sessions/` の中に古い版が置いた socket)
- `<path> is a symlink left for older hyoui binaries; remove it once none of them run (DR-0041)` (socket が無くても symlink が残っていれば出る)

または、古い版で起動した session が新しい版の `hyoui list` に出ず、id を指定しても見つからない。

## 切り分け (始める前の状態を確かめる)

上げる前の (古い版の) `hyoui` で打つ:

```sh
ls -la ~/.local/state/hyoui/
find ~/.local/state/hyoui -maxdepth 2 -name '*.sock'
[ -n "${XDG_RUNTIME_DIR:-}" ] && ls -la "$XDG_RUNTIME_DIR/hyoui"
hyoui --version
hyoui list --all-namespaces
```

確かめること:

- 状態の root 直下に `*.sock` / `*.lock` / `.dir.lock` が、root 直下の dir (`web/` と `sessions/` 以外) に `*.sock` がある。これが古い置き場で、新しい版は読まない
- `sessions/` が既にあれば、中の `*.sock` の名前が全部 UUID (小文字・ハイフン付き) か。古い版で `--namespace=sessions` を使って起こした session は UUID でない名前でここに居て、新しい版は読まない
- `$XDG_RUNTIME_DIR` が設定されていれば (macOS では通常無い)、`$XDG_RUNTIME_DIR/hyoui` の下も古い置き場 (古い版はこの dir が在るとそこに socket を置いた)。新しい版はここを読み書きしない
- 古い版の `list --all-namespaces` で、どの session が今動いているか (STATUS が live / stopped / no-response) を控える。新しい版からは見えなくなるので、ここが最後に一覧できる場所
- `HYOUI_NAMESPACE` を設定している `.envrc` や shell の設定があるか (例: `grep -rl HYOUI_NAMESPACE <プロジェクトを置いている dir> --include=.envrc`)。新しい版はこの変数を読まない (下の「`HYOUI_NAMESPACE` を使っていた場合」)

## 対処

### 1. 古い版の実行ファイルを残す (新しい版を入れる前)

新しい版は古い session を id で指定できない (kill / input / attach 等)。古い session を外から操作し続けたい間は、古い版の実行ファイルを手元に残す。Homebrew で入れている場合、`brew upgrade` の後の `brew cleanup` で古い版の Cellar が消えうるので、先に写す。

```sh
cp "$(readlink -f "$(command -v hyoui)")" ~/hyoui-before-dr-0041
~/hyoui-before-dr-0041 --version
```

確かめること:

- 写した実行ファイルが古い版 (v0.14.0 より前) を名乗る

### 2. 新しい版を入れる

```sh
brew upgrade hyoui    # Homebrew の場合。ほかの入れ方ならその手順で上げる
hyoui --version
hyoui list
```

ソースから build した hyoui も使っているなら (web gateway の unit の `binary_path` が指している等)、それも新しい版にする (`<repo>` で `cargo build --release`)。

確かめること:

- `hyoui --version` が v0.14.0 以降
- `hyoui list` が古い置き場の警告を stderr に出し、古い session を一覧に出さない (= 読んでいない)。新しく起こした session だけが並ぶ
- 新しい版で起こした session の socket が `~/.local/state/hyoui/sessions/<uuid>.sock` にある

### 3. 新旧が混在する間の操作

| したいこと | 方法 |
|---|---|
| 古い session を操作する | 手順 1 で残した古い版で打つ: `~/hyoui-before-dr-0041 attach <id>` (dir にある session は `--namespace=<dir>`) |
| 古い session を止める | 古い版で `kill <id>`。古い版が無ければ、古い版の `status` か `ps` で daemon の pid を引き、`kill <pid>` を送る (DR-0041 決定 7) |
| 新しい session を古い版から見る | 古い版は `sessions/` を namespace `sessions` として読むので、`~/hyoui-before-dr-0041 list --namespace=sessions` / `attach --namespace=sessions <uuid>` で届く |
| 古い版で session を起こす | `--namespace=sessions` は使わない。古い版はそこに UUID でない名前の socket を作り、新しい版はそれを session として読まずに警告だけ出す (届かないのは他の古い置き場と同じ) |

### 4. web gateway を新しい版で起こし直す (gateway を動かしている時)

監督者は unit ごとに `<binary_path> web daemon run <unit>` を起こす。子が新しい版になると、gateway の一覧 (`/api/sessions`) は `sessions/` の session だけになり、古い session はブラウザから見えなくなる (古い session を見る口は手順 3 の古い版だけになる)。

```sh
hyoui web service register
hyoui web daemon restart --all
hyoui web service status
hyoui version
```

確かめること:

- `service register` が差分で止まらない (場所を決める変数に `HYOUI_STATE_DIR` が加わったが、未設定同士なので既存の定義と食い違わない)。出力の `env` に `XDG_RUNTIME_DIR` が無い
- `service status` の `root` が状態の root の実体、`warnings` に場所の食い違いが無い
- `version` で監督者と全 unit の `restart_needed` が `false`

### 5. 片付け (古い版が手元で 1 つも動かなくなってから)

古い置き場を消してよい条件は版で決める: v0.14.0 より前の hyoui (パッケージで入れた版・ソースから build した版・web の監督者・その子・古い session の daemon の全部) が手元で 1 つも動いていないこと (DR-0041 決定 7)。

```sh
pgrep -fl hyoui
~/hyoui-before-dr-0041 list --all-namespaces
```

確かめること:

- `pgrep` に出る hyoui が全部新しい版である (`ps -o pid,lstart,command -p <pid>` で起動時刻と実行ファイルを見る。古い版の path や手順 1 の写しが居ないこと)
- 古い版の `list --all-namespaces` で、`sessions` 以外の namespace に live の session が無く、namespace `sessions` に UUID でない名前の live の session が無い (残っているのが stale だけなら、古い版の `list` が片付ける)

満たしたら、状態の root 直下の古いファイル、`sessions/` / `web/` 以外の dir、`sessions/` の中の UUID でない名前のファイル、旧版の runtime dir、残した symlink を消す:

```sh
cd ~/.local/state/hyoui
ls -la
rm -f ./*.sock ./*.lock ./.dir.lock
# sessions/ と web/ 以外の dir (symlink を含む) を 1 つずつ中身を見てから消す
ls -la <dir> && rm -r <dir>
# sessions/ の中の UUID でない名前の socket と lock (hyoui list の警告に出た path)
ls -la sessions/ && rm -f sessions/<UUID でない名前>.sock sessions/<UUID でない名前>.lock
[ -n "${XDG_RUNTIME_DIR:-}" ] && ls -la "$XDG_RUNTIME_DIR/hyoui" && rm -r "$XDG_RUNTIME_DIR/hyoui"
rm ~/hyoui-before-dr-0041
hyoui list
```

確かめること:

- `hyoui list` / `hyoui web daemon status` が古い置き場の警告を出さない

## `HYOUI_NAMESPACE` を使っていた場合

新しい版は `HYOUI_NAMESPACE` を読まず、既定の tag を env で与える仕組みも無い。その `.envrc` の dir で起こした session は既定の面 (`~/.local/state/hyoui/sessions/`) に入り、`hyoui list` で他の session と並ぶ。使い方に応じて次のどちらかに書き換える。

- session の集まりを他から見えないように分けたかった: `HYOUI_STATE_DIR` で面を分ける (MANUAL の「session id と面」)
- 一覧で分類できればよかった: `hyoui run --tag key=value` で tag を付け、`hyoui list --tag` で絞る

`--namespace` を付けた既存の呼び出しは、今の版でも起動できる (option は捨てられ、stderr に注意が出る)。

## socket の置き場を直接読むツールを使っている場合

`hyoui list` を通さず、状態の root の下の socket を直接探すツールは、`<状態の root>/sessions/` を読む版になるまで新しい版の session を見つけられない。ccmsg の hyoui 連携は、DR-0041 を決めた時点ではこの形で session を探していた (今の ccmsg が新しい置き場に対応しているかは未検証)。使っているツールが対応しているかは、ツールの側で確かめる。

## ロールバック

新しい版で起こした session は `sessions/` にあり、古い版からは namespace `sessions` として届く (手順 3)。版を戻すだけで、置き場を戻す作業は無い。

1. 新しい版で起こした session を古い版から止めるか、終わるのを待つ (`~/hyoui-before-dr-0041 kill --namespace=sessions <uuid>`)
2. パッケージで入れた版とソースから build した版を v0.14.0 より前の版に戻す
3. `hyoui web daemon restart --all` で gateway を古い版で起こし直す (`service register` で固定した env に `HYOUI_STATE_DIR` は入っていないので、そのままでよい)
