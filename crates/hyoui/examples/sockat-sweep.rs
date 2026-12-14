//! test の後片付け: sockat が置き場 (`/tmp/sockat-<uid>` 等) に残した、終了済みプロセスの
//! ディレクトリと symlink を消す。
//!
//! hyoui の test は長い socket パスで bind するので、test のプロセスごとに sockat の置き場へ
//! ディレクトリが 1 つ残る。sockat は自動では消さず、macOS の `/tmp` は再起動まで残すため、
//! `just test` の最後にこれを呼ぶ。生きているプロセスの分は消えない (sockat が flock で見分ける)
//! ので、並行する test や動いている daemon があっても安全。
fn main() {
    if let Err(error) = sockat::sweep() {
        eprintln!("sockat-sweep: {error}");
        std::process::exit(1);
    }
}
