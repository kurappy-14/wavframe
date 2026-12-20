# WavFrame

WAV・MP3をWAVに連結し、静止画と音声から非圧縮PCM音声の動画を作る、Rust製Windows GUI。
Windows 10 / 11（x64）向けです。WavFrame本体は [MIT](LICENSE) です。

## 使い方

1. ZIPをフォルダに展開し、`WavFrame.exe` を起動します。
2. **WAV連結**・**動画作成**・**動画一括作成**のいずれかを選びます。
3. エクスプローラーからWAV・MP3をドロップするか、**音声を追加…**を使います。
   連結は一覧順です。行をドラッグするか、項目を選んで**上へ**・**下へ**で並べ替えられます。
   **音声一覧をすべて削除**を押すと、元のファイルを残したまま一覧を空にできます。
   動画ではPNG・JPEG・WebPの静止画を1枚追加し、画面のプレビューで確認できます。一括作成では同じ画像で音声ファイルごとに動画を作ります。
4. 出力フォルダと、動画の場合は形式（初期値はMOV）と映像エンコード方式を確認して**変換開始**を押します。
   初期フォルダは最初の音声ファイルの親フォルダです。並べ替えでは変わりません。そのフォルダの音声をすべて一覧から外すと、残った一覧の先頭（空なら次に追加した音声）に合わせて更新されます。
   手入力や**参照…**で指定した出力先は、音声を入れ替えても保持されます。**自動**を押すと、一覧の先頭の音声に合わせた自動設定に戻ります。
   連結は `merged.wav`、動画は `元の名前.mov` または `元の名前.mkv` になります。
5. 同名出力があるときは、対象ごとに上書き・スキップ・残りの処理の中止を選びます。
   画面下部に進捗バーが表示されます。**中止**しても完成済みの出力は残ります。
   エラーの詳細は結果欄の**診断メッセージ**で確認できます。

MP3はFFmpegで24 bit整数PCMに復号します。この段階ではサンプルレートとチャンネル数を維持します。WAVとMP3を混ぜて連結できます。
同じ音声仕様の連結はPCMを直接コピーします。異なる整数PCMでは、最大のサンプルレート・ビット深度に合わせます。
モノラルとステレオの混在ではモノラルを左右同じ値にし、変換する前に入力・出力の仕様を表示して承認を求めます。
仕様の異なる浮動小数点PCMを含む組み合わせ、格納幅と有効ビット深度が異なる仕様どうしの自動変換、その他のチャンネル構成の混在には対応しません。
RIFF WAVの出力上限は約4 GiBです。

動画は1920 × 1080、30 fps、H.264です。静止画は縦横比を保って中央に置き、大きい場合だけ縮小し、余白を黒にします。
動画のPCMはストリームコピーし、形式とPCMの全バイトを確認してから保存します。映像だけを音声末尾を覆うフレーム数に切り上げます。
選んだ形式で元の音声仕様を保持できない場合は失敗として表示されます。別の形式を試せます。
処理中は出力フォルダに一時ファイルを使います。動画の検証には動画本体に加えてPCM相当の空き容量が必要です。MP3入力では復号したPCMの一時ファイル分も必要です。

### 映像エンコードの高速化

| 設定 | 動作 |
| --- | --- |
| CPU 標準（初期値） | 従来の `libx264 medium` でエンコードします。 |
| CPU 高速 | `libx264 veryfast` を使います。GPUなしで高速化でき、静止画の短い動画にも向いています。 |
| GPU 自動 | NVIDIA NVENC → Intel Quick Sync → AMD AMF → Windows Media Foundation の順に試験エンコードし、最初に成功した方式を使います。 |
| GPU 個別指定 | NVIDIA NVENC・AMD AMF・Intel Quick Sync・Windows Media Foundation の中から、試す方式を指定します。 |

GPUが使えない場合は、利用できる `libx264` があれば**CPU 高速**に切り替えます。実際に使った方式と切り替え理由は画面で確認できます。
GPUを使用するのは動画のH.264エンコードだけです。MOV／MKV、1920×1080・30 fps、PCMのコピーと照合はどの方式でも同じです。
速度、映像の画質、ファイルサイズは、GPU・ドライバー・エンコード方式によって異なります。

## FFmpegの配置

[FFmpegのダウンロードページ](https://ffmpeg.org/download.html)からWindows x64向けのビルドを入手します。
CPUでの動画エンコードには `libx264`、GPUでの動画エンコードには選択方式に対応したFFmpegビルドとGPUドライバーが必要です。
`ffmpeg.exe` と `ffprobe.exe` を **`WavFrame.exe` と同じフォルダ**に置くか、
2本があるフォルダを `PATH` に追加してから起動します。実行ファイルと同じフォルダが優先です。
同一仕様でのWAV連結はFFmpegなしでも利用できます。アプリはFFmpegを自動ダウンロードしません。

## Windowsでのビルドと起動

[rustup](https://rustup.rs/) でRust stableを、Visual Studio Build Toolsで「C++によるデスクトップ開発」とWindows SDKをインストールします。
リポジトリのルートでPowerShellから実行します。

```powershell
rustup target add x86_64-pc-windows-msvc
cargo run --locked --target x86_64-pc-windows-msvc
cargo build --release --locked --target x86_64-pc-windows-msvc
```

リリース用の実行ファイルは `target\x86_64-pc-windows-msvc\release\wavframe.exe` です。

## ZIP配布

初回公開は **FFmpeg別途導入版**を基本とします。Rustの依存ライセンスを生成するため `cargo-about` を使用します。

```powershell
rustup component add rust-docs
cargo install cargo-about --locked --features cli
powershell -ExecutionPolicy Bypass -File .\scripts\package.ps1
```

`dist\WavFrame-<バージョン>-windows-x64-ffmpeg-separate.zip` に、EXE、README、MITライセンス、第三者のライセンス文書が入ります。
配布前に生成された文書とビルドの内容を照合してください。GitHub ReleasesにこのZIPを登録できます。

**FFmpeg同梱版**には同じWavFrame実行ファイルを使い、`ffmpeg.exe` と `ffprobe.exe` をその隣に入れます。
採用ビルドのバージョン、構成（`ffmpeg -version`・`ffmpeg -buildconf`）、入手元、適用ライセンスを確認し、`THIRD_PARTY_NOTICES.txt` の同梱物欄に記載します。
`--enable-nonfree` のビルドは再配布しません。`libx264` などGPL対象の構成の場合はGPLに従い、
ライセンス全文と、配布するバイナリに対応するソースコードなど必要なものを提供します。
ビルドの由来や条件を確認できない場合は別途導入版のみを公開します。

## テスト

```powershell
cargo fmt --check
cargo clippy --all-targets --locked -- -D warnings
cargo test --locked
# 動画・再サンプリング・プロセス中止のテストを含める場合：
# libx264・libmp3lame対応の ffmpeg.exe と ffprobe.exe を PATH に追加してから実行
cargo test --locked -- --include-ignored
```

テストは短い合成WAV、MP3、PNG、JPEG、WebPを一時フォルダに作成します。
手順と検証結果は [受け入れテスト](tests/ACCEPTANCE.md) を参照してください。
