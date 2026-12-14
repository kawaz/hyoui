# runbook: v0.9.x の web gateway を DR-0038 の形 (unit = config ファイル、置き場 `hyoui/web/`、hash 付き label) へ移す

- Status: Active
- 対象: v0.9.46〜v0.9.67 の `hyoui web service register` で監督者を OS に載せ、unit を動かしている環境を、v0.10.1 以降へ上げる利用者。この範囲の版の監督者は DR-0034 の形 (登録簿に設定値、状態 `~/.local/state/hyoui-web/`、label `jp.kawaz.hyoui-web.supervise`、Linux では systemd user unit `hyoui-web-supervise`) で動いている
- 対象外: v0.9.45 以前 (監督者を持たず、gateway 1 台を別の label で OS に載せる構成) から上げる場合は、この手順の対象外である。手順もロールバックも、この構成では成り立たない
- 関連: [DR-0038](../decisions/DR-0038-web-unit-is-a-config-file.md) (決定 2 / 4 / 5 と移行節)、[DR-0034](../decisions/DR-0034-service-multi-unit-and-stable-unstable-ha.md)、[DR-0036](../decisions/DR-0036-passkey-auth-for-web-endpoints.md) (passkey の state)

手順は macOS (launchd) で書く。Linux (systemd) の読み替えは各手順に添えるが、systemd の経路は未検証。

例は、unit が 2 つ (`stable` が `127.0.0.1:43690` で Homebrew の `hyoui` を、`unstable` が `127.0.0.1:43691` でソースから build した `<repo>/target/release/hyoui` を指す) の構成で書く。unit の名前・数・port・binary は、切り分けで見た旧登録簿の値に読み替える。`<repo>` は hyoui のソースを置いた dir の実在する絶対パス (例: `/Users/me/src/hyoui`) に置き換えて打つ。文字どおり `<repo>` のまま書くと、手順 4 の config では config ファイルの dir からの相対パスとして解かれ、存在しない binary を指す。

移行は手作業で行う。DR-0038 は自動移行のコードを持たない (一度しか通らないコードを製品に残さない)。

## 症状 (この runbook を開く時)

新しい版の `hyoui web ...` が stderr に次のどれかを出す:

- `~/.local/state/hyoui-web is not read by this hyoui; move it to ...`
- `~/Library/Logs/hyoui-web is not read by this hyoui; ...`
- `.../jp.kawaz.hyoui-web.supervise.plist is the supervisor definition under an old label; ...` (Linux では `.../systemd/user/hyoui-web-supervise.service`)

または `hyoui web daemon list` が空で、`hyoui web service status` が `registered: false` を返す。

## 切り分け (始める前の状態を確かめる)

```sh
ls -la ~/.local/state/hyoui-web ~/.local/state/hyoui-web/units
cat ~/.local/state/hyoui-web/units/*.toml
ls ~/Library/LaunchAgents/ | grep -i hyoui        # Linux: ls ~/.config/systemd/user/ | grep -i hyoui
ls -d ~/.config/hyoui ~/.local/state/hyoui/web 2>&1
```

確かめること:

- 旧登録簿にある unit の名前・`listen`・`binary` を控える (手順 4 の config をこの値に合わせる)
- `~/Library/LaunchAgents/jp.kawaz.hyoui-web.supervise.plist` (Linux: `~/.config/systemd/user/hyoui-web-supervise.service`) がある
- `~/.config/hyoui/web` と `~/.local/state/hyoui/web` がまだ無い (あれば中身を見てから進める)

## 対処 (移行手順)

### 0. 新しい版を用意する (この時点では止まらないが、手順 1 まで間を空けない)

`brew upgrade` 等で unit の binary が新しい版に入れ替わると、稼働中の古い監督者が unit を上げ直す時 (子が落ちた時、`daemon restart` 等) に新しい版の binary で `web daemon run <name>` を起こす。新しい版は旧形式の登録簿を読まないので、その unit は上がらない。動いている子はそのまま動き続けるので即座には止まらないが、手順 0 から手順 1 までは続けて行う。

```sh
brew upgrade hyoui    # Homebrew の場合。ほかの入れ方ならその手順で上げる
hyoui --version
(cd <repo> && cargo build --release)    # ソースから build した binary を unit に使っている場合
<repo>/target/release/hyoui --version
hyoui web service status | grep -E '"(label|root)"'
```

確かめること:

- unit が使う binary がすべて v0.10.1 以降である (監督者は各 unit の binary に `web daemon run <name>` を渡すので、古い版の binary は新しい登録簿を読めず子が上がらない)
- `label` が `com.github.kawaz.hyoui.web.supervise.<hash>` (8 桁) で、`root` が状態の root (既定 `~/.local/state/hyoui`) の実体である。この label を手順 6 で使う

**ここから手順 6 の register が終わるまで全断** (全 unit が止まる)。

### 1. 旧 label の監督者を降ろす (全断の始まり)

```sh
launchctl bootout "gui/$UID/jp.kawaz.hyoui-web.supervise"
launchctl enable "gui/$UID/jp.kawaz.hyoui-web.supervise"
mv ~/Library/LaunchAgents/jp.kawaz.hyoui-web.supervise.plist ~/jp.kawaz.hyoui-web.supervise.plist.bak
```

Linux では `systemctl --user disable --now hyoui-web-supervise.service` の後、`~/.config/systemd/user/hyoui-web-supervise.service` を同じように退避して `systemctl --user daemon-reload` する。

確かめること:

- `launchctl print "gui/$UID/jp.kawaz.hyoui-web.supervise"` が「Could not find service」になる
- `lsof -iTCP:43690 -iTCP:43691 -sTCP:LISTEN` (unit の port を並べる) が何も返さない (子 gateway も止まった)
- 定義ファイルは消さずに `.bak` に退避してある (ロールバック用)

`enable` は、以前の `service stop` が残した「上げない」指示を label から外すため。新しいバイナリは旧 label を操作しないので、ここは launchctl を直接叩く。

### 2. 状態 dir を移し、古い名前を symlink にする

```sh
mkdir -p ~/.local/state/hyoui
mv ~/.local/state/hyoui-web ~/.local/state/hyoui/web
ln -s hyoui/web ~/.local/state/hyoui-web
mkdir -p ~/hyoui-web-units.bak
mv ~/.local/state/hyoui/web/units/*.toml ~/hyoui-web-units.bak/
rm -f ~/.local/state/hyoui/web/supervisor.sock
```

確かめること:

- `ls -la ~/.local/state/hyoui-web` が `hyoui/web` への symlink である
- `~/.local/state/hyoui/web/auth.json` と `pending.json` (+ `.lock`) がある (passkey を登録していれば、その登録はこのファイルにあるので、失うと全部失効する)
- `~/.local/state/hyoui/web/units/` が空 (旧形式の登録簿は新しいバイナリが読まないので、`.bak` に退避して手順 5 で作り直す)

### 3. 監督者のログ dir を移し、古い名前を symlink にする (macOS)

```sh
mkdir -p ~/.local/state/hyoui/web/logs
mv ~/Library/Logs/hyoui-web/* ~/.local/state/hyoui/web/logs/
rmdir ~/Library/Logs/hyoui-web
ln -s ~/.local/state/hyoui/web/logs ~/Library/Logs/hyoui-web
```

確かめること:

- `ls -la ~/Library/Logs/hyoui-web` が `~/.local/state/hyoui/web/logs` への symlink である
- 旧監督者のログ (`jp.kawaz.hyoui-web.supervise.log` 等) と unit のログ (`<unit>.log`) が `~/.local/state/hyoui/web/logs/` に並ぶ

### 4. unit の config を書く

```sh
mkdir -p ~/.config/hyoui/web
cat > ~/.config/hyoui/web/base.toml <<'TOML'
# 全 unit の土台。共通の設定 (assets_dir 等) はここに書く。
[web]
TOML
cat > ~/.config/hyoui/web/stable.toml <<'TOML'
extends = "base.toml"

[web]
state_dir = "/Users/me/.local/state/hyoui"
listen = "127.0.0.1:43690"
binary_path = "/opt/homebrew/bin/hyoui"
TOML
cat > ~/.config/hyoui/web/unstable.toml <<'TOML'
extends = "base.toml"

[web]
state_dir = "/Users/me/.local/state/hyoui"
listen = "127.0.0.1:43691"
binary_path = "<repo>/target/release/hyoui"    # <repo> を実在する絶対パスに置き換える
TOML
```

`<<'TOML'` は中の文字列を展開しないので、`<repo>` や `$HOME` はそのまま書き込まれる。書き込んだ後に `cat ~/.config/hyoui/web/unstable.toml` で、`binary_path` と `state_dir` が `/` で始まる実在のパスになっていることを見る。

確かめること:

- `binary_path` と `state_dir` は絶対パスで書く。相対パスは config ファイルの dir (`~/.config/hyoui/web/`) からの相対として解かれる
- 各 config に `binary_path` がある (無いと手順 5 で `add` を打った binary が焼かれ、ソースから build した binary で打つと全 unit がその binary を指す)
- 各 config に `state_dir` (この面の状態の root の絶対パス) がある。無い config は `add` と `daemon run <name>` が断る (DR-0038 決定 9)。`base.toml` には書かない
- `listen` が切り分けで見た旧登録簿の値と同じ (前段の reverse proxy がその port を指しているなら変えない)

### 5. unit を登録する

```sh
hyoui web daemon add stable     # 既にある stable.toml をそのまま登録する (書き換えない)
hyoui web daemon add unstable
hyoui web daemon list
```

確かめること:

- `add` の出力の `name` が unit の名前、`generated: false`、`listen` と `binary_path` が手順 4 の値
- `add` の出力の `binary_exists` が `true`。binary が無くても `add` は warnings に「does not exist yet」を足すだけで登録を通すので、`false` のまま次へ進むと、手順 6 で監督者を載せてもその unit は上がらない。`false` なら `hyoui web daemon remove <name>` で外し、config の `binary_path` を直してから `add` し直す
- unit の port を旧監督者の子がまだ掴んでいると、`add` は使用中として断る。手順 1〜3 で旧監督者を止めてから打つ
- `add` が `supervisor.running: false` と「次に監督者が上がった時に起きる」旨の note を出す (この時点では監督者が居ないので正しい)
- `cat ~/.local/state/hyoui/web/units/stable.toml` が `config` / `binary_path` / `enabled` / `added_at` だけを持つ

### 6. 新しい label で監督者を載せる (全断の終わり)

普段使う対話 shell から打つ (その shell の `HOME` / `XDG_CONFIG_HOME` / `XDG_STATE_HOME` と `PATH` が定義に固定される。別の env の shell から打つと別の面の監督者になる)。

```sh
hyoui web service register
```

確かめること:

- 出力の `label` が手順 0 で見た `com.github.kawaz.hyoui.web.supervise.<hash>`、`changed: true`
- 出力の `env` に `HOME` / `XDG_CONFIG_HOME` / `XDG_STATE_HOME` / `PATH` が入っている
- 新しい label の定義はまだ無かったので `--force` は要らない。`location_env_drift` で止まった場合は `differences` を読み、意図した値なら `--force` を付けて打ち直す

### 7. 確かめる

```sh
hyoui web service status
hyoui web daemon status
hyoui version
hyoui web passkey list
hyoui list
curl -s http://127.0.0.1:43690/healthz; echo
curl -s http://127.0.0.1:43691/healthz; echo
```

確かめること:

- `service status`: `label` が新しい label、`root` が状態の root の実体、`registered: true`、`running: true`、`instances` に全 unit、`warnings` に場所の食い違いが無い
- `daemon status`: 全 unit が `enabled: true` / `running: true`、`config` が手順 4 のファイル、`listen` が手順 4 の値
- `version`: 監督者と全 unit の `running` / `on_disk` が並び、`restart_needed: false`
- `passkey list`: 移行前と同じ登録が並ぶ (失効していない)
- `list`: `supervisor` という session が出ない
- `/healthz` が全 unit で `ok`
- stderr の警告は「`~/.local/state/hyoui-web` / `~/Library/Logs/hyoui-web` が symlink として残っている」の 2 件だけ。旧 label の定義の警告が出ない
- 前段の reverse proxy を置いているなら、そこを経由してブラウザから開け、passkey でサインインできる

### 8. 退避したものを消す (確かめ終えてから)

```sh
rm ~/jp.kawaz.hyoui-web.supervise.plist.bak
rm -r ~/hyoui-web-units.bak
```

## ロールバック (手順 1 以降で戻す時)

新しいバイナリは旧 label を操作せず、旧形式の登録簿も読まないので、戻す時は**古い版の hyoui** で旧 label を載せ直す。

1. 新しい label を降ろす: `hyoui web service unregister` (新しい版で打つ)
2. 退避した登録簿を戻す: `mkdir -p ~/.local/state/hyoui/web/units && mv ~/hyoui-web-units.bak/*.toml ~/.local/state/hyoui/web/units/` (新しい形で `add` した `<unit>.toml` は先に消す)
3. symlink を外して dir を元の名前へ戻す: `rm ~/.local/state/hyoui-web && mv ~/.local/state/hyoui/web ~/.local/state/hyoui-web`、`rm ~/Library/Logs/hyoui-web && mkdir ~/Library/Logs/hyoui-web && mv ~/.local/state/hyoui-web/logs/jp.kawaz.hyoui-web.supervise.log ~/Library/Logs/hyoui-web/`
4. unit が使う binary をすべて移行前の版 (v0.9.46〜v0.9.67 のどれか) に戻す (新しい版のままだと旧形式の登録簿を読めない)
5. 旧定義を戻して載せる: `mv ~/jp.kawaz.hyoui-web.supervise.plist.bak ~/Library/LaunchAgents/jp.kawaz.hyoui-web.supervise.plist && launchctl bootstrap "gui/$UID" ~/Library/LaunchAgents/jp.kawaz.hyoui-web.supervise.plist`
6. 確かめる: 古い版の `hyoui web daemon status` で全 unit が running、`/healthz` が全 unit で `ok`。passkey を登録していた場合は `hyoui web passkey list` が移行前と同じ (`web passkey` の verb は v0.9.52 以降の版にある)

`~/.config/hyoui/web/` は古い版が読まないので、残しておいても害は無い。

## 予防 (symlink と警告を消す条件)

- **symlink を消す条件**: v0.10.1 より前の hyoui が手元で 1 つも動いていないこと (パッケージで入れた版、ソースから build した版、監督者とその子の全部が v0.10.1 以降)。`ps -o pid,args -ax | grep '[h]youi'` で動いているバイナリを確かめ、各 path の `--version` が v0.10.1 以降であれば満たす
- 満たしたら symlink を消す: `rm ~/.local/state/hyoui-web ~/Library/Logs/hyoui-web`。消すと「symlink が残っている」の警告は出なくなる
- **旧 label の警告が消える条件**: `~/Library/LaunchAgents/jp.kawaz.hyoui-web.supervise.plist` (と Linux なら `~/.config/systemd/user/hyoui-web-supervise.service`) が無いこと。手順 1 で退避していれば移行直後から出ない

## 関連

- DR-0038 決定 4 (置き場と OS 登録名、label の hash)、決定 5 (env の固定と差分での停止)、移行節 (symlink を残す方式)
- `crates/hyoui-cli/src/web_service.rs` (`SERVICE_LABEL_PREFIX` / `label_for_root` / `register_checked`)
- `crates/hyoui-cli/src/web_daemon/mod.rs` (`warn_legacy_state_dir`)
- [MANUAL の「ブラウザから操作する」](../MANUAL-ja.md#12-ブラウザから操作する-web) — unit の config と登録の仕組み
