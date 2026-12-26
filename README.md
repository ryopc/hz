# hyperz (hz)

大ファイル向けの高速アーカイブツール。形式 v1（`.hz`）。

## 特徴

- **大ファイル最適化**: 既定 4 MiB ブロック単位で圧縮・並列展開
- **圧縮率**: zstd -19 と ±3% 以内（既定レベル 3 で zstd -3 の 90% 以上の速度）
- **部分展開**: 任意エントリは対象ブロックのみ復号して読み出し
- **整合性**: 全ブロック・索引に xxh64 を付与し、破損を必ず検出
- **圧縮不能データの膨張防止**: 圧縮後サイズが元以上なら無圧縮で格納

## インストール

```bash
cargo build --release
# ./target/release/hyperz が生成される
```

## 使い方

### アーカイブ作成

```bash
hyperz create archive.hz file1.txt dir/ file2.bin
```

複数のファイル・ディレクトリを指定可能。ディレクトリは再帰的に追加されます。

### 一覧表示

```bash
hyperz list archive.hz
```

サイズ・パーミッション・種類・パスを表示します。

### 展開

```bash
hyperz extract archive.hz -o outdir
```

`--force` で既存ファイルを上書きします（既定は拒否）。

```bash
hyperz extract archive.hz -o outdir --force
```

### 整合性検証

```bash
hyperz test archive.hz
```

全ブロックの xxh64 と索引チェックサムを検証し、問題なければ `ok` を表示します。

## 形式 v1 のバイナリ仕様（概要）

すべてリトルエンディアン。

```
+----------------------+
| Header (32 bytes)    | magic "HZ1\0" | version u16 | flags u16 | block_size u32
|                      | entry_count u32 | index_offset u64 | reserved [8]
+----------------------+
| Block (repeated)     | block_header 20B: comp_len u32 | raw_len u32 | codec u8 | pad[3] | xxh64 u64
|                      | payload [comp_len]
+----------------------+
| Index                | zstd 圧縮された IndexEntry 列
+----------------------+
| Footer (24 bytes)    | index_offset u64 | index_len u32 | index_xxh64 u64 | magic "HZ1E" [4]
+----------------------+
```

- `codec`: 0 = 無圧縮, 1 = zstd
- 索引レコード: `path_len u16 | path | kind u8 | mode u32 | mtime i64 | raw_size u64 | first_block u32 | block_count u32 | offset_in_first_block u32 | xxh64 u64`
- ブロックサイズ既定: 4 MiB

## 注意点（v1 のスコープ外）

- 暗号化・署名、差分・インクリメンタル更新、修復モード、GUI
- symlink は格納されません（警告スキップ）
- フッター欠落のファイルは「不完全」として拒否されます

## ライセンス

未定

Co-authored-by: kai <kai@ryopc.org>
