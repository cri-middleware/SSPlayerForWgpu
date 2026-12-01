# ロードとアセット

**ロードはどの Face でも 1 呼び出しです。** パック本体、どちらのエクスポートモードのアトラスも、そしてインスタンスパーツが再生する兄弟 `.ssab` まで再帰的に解決します。テクスチャを自分で集める必要はありません。

=== "Rust"

    ```rust
    let mut player = SSPlayer::new();
    player.load("assets/overall/Instance.ssab")?;   // 依存するものすべて
    player.set_animation("anime_1")?;
    player.play();
    ```

=== "C"

    ```c
    ss_player_t *player = ss_scene_create_player(scene);
    ss_player_load(player, "assets/overall/Instance.ssab");
    ss_player_set_animation(player, "anime_1");
    ss_player_play(player);
    ```

=== "JavaScript"

    ```js
    const player = surface.createPlayer();
    await player.load('/assets/Instance.ssab');   // 非同期: パックとアトラスを取得する
    player.setAnimation('anime_1');
    player.play();
    ```

=== "Bevy"

    ```rust
    commands.spawn(SsPlayer {
        pack: asset_server.load("Ringo/Ringo.ssab"),
        animation: "wait1".into(),
        ..default()
    });
    ```

## 1 回のロードが実際に取ってくるもの

3 種類あり、2 番目が事故のもとです：

1. **パック本体**（指定したパス／URL から）。
2. **両方のテクスチャテーブルにあるアトラス。** ドローバッチのテクスチャキーは、通常のパーツではセルマップの名前ハッシュですが、アーティストがエディタの**テクスチャ変更**属性（TextureChange、`TCHG`）でキーを打ったパーツでは*テクスチャファイル名*のハッシュです。セルマップだけを読むホストは 2 つ目を取りこぼし、しかもそれは静かに壊れます：1×1 の白テクスチャにフォールバックし、白いシルエットで描かれるだけで、エラーも警告もカウンタも動きません。
3. **インスタンスパーツ用の兄弟パック** — 別キャラクターのアニメーションを内部で再生するもの。
   `<パック自身のディレクトリ>/<名前>.ssab` として解決されます。

同じファイルが 2 つのハッシュで 2 回名指しされることがあります。これは正常です。フェッチの重複排除は**ハッシュではなくパスで**行ってください。

## パスは `.ssab` 基準で解決されます

`load` に渡すのはパス（URL）1 つです。以降パックが名指しするものはすべて、**そのファイルが実際に置かれていたディレクトリ**を基準に解決されます。エクスポータがそのように相対パスを書いているためです。

つまり：エクスポートしたパックとアトラスは同じ場所に置き、渡すのは `.ssab` のパス（ディレクトリでもアトラスでもなく）にしてください。

## `load` が返った時点で GPU に何があるか

Rust と C の Face では、借用モデルによってフレームが始まるまでデバイスが貸し出されないため、ロードはバイト列を読むところで止まります。読んだものは**最初の `update`** でデコードされ、アップロードされます。これは埋め込みアトラスが従来からたどってきたタイミングとまったく同じです。そのため、ロード直後の時点ではレンダラーはまだテクスチャのサイズを知りません。最初のフレームより後に問い合わせてください。

JavaScript の Face ではページのコンテキストが最初からデバイスを持つので、`await player.load(...)` が解決した時点で、取得したアトラスはデコードされ、アップロードされています。

## 届かなかったもの：エラーではなく `missing`

**ロードが失敗するのは `.ssab` 本体が読めなかったときだけです。** アトラス 1 枚の欠落でキャラクター全体を失ってはいけないので、それ以外に届かなかったものは、分岐に使えるリストとして返ります。`.ssab` の中身は検証しないので、自分で変換したパックか信頼できるパックだけをロードしてください。

=== "Rust"

    ```rust
    player.load("assets/overall/Instance.ssab")?;   // Err は .ssab 本体が読めなかった場合のみ
    for missing in player.missing_assets() {
        eprintln!("missing {:?}: {}", missing.kind, missing.name);
    }
    ```

=== "C"

    ```c
    if (ss_player_load(player, path) != SS_OK) {
        fprintf(stderr, "%s\n", ss_last_error());
    } else if (ss_player_missing_count(player) > 0) {
        ss_missing_asset_t m;
        for (uint32_t i = 0; i < ss_player_missing_count(player); i++) {
            if (ss_player_missing_at(player, i, &m) == SS_OK) {
                fprintf(stderr, "missing: %s\n", m.name);
            }
        }
    }
    ```

=== "JavaScript"

    ```js
    await player.load('/assets/Instance.ssab');   // reject するのは .ssab 本体だけ
    for (const m of player.missingAssets()) {
      console.warn('missing', m.kind, m.name);
    }
    ```

開発中に一度は確認してください。「ロードは通るのに白いシルエットで描かれる」はほぼ確実にここのエントリが原因です。

## すでにバイト列を持っている場合

自分でファイルを取得したホスト（ドラッグ＆ドロップ、バンドラ、アーカイブ、エンジンのアセットシステム）は、バイト列を直接登録します。アトラスや兄弟パックを `.ssab` の隣に置いたフォルダごとドロップされた場合は、リーダーを渡して `load` 1 回で読むほうが向いています。[ブラウザでは](#in-a-browser)を参照してください。

=== "Rust"

    ```rust
    player.load_ssab("Character", &bytes)?;   // 登録し、選択対象のパックにする
    player.add_ssab("Effect", &other)?;       // 登録のみ。インスタンスパーツが使う名前で
    ```

=== "C"

    ```c
    ss_player_load_ssab(player, "Character", data, len);
    ss_player_add_ssab(player, "Effect", other, other_len);
    ```

=== "JavaScript"

    ```js
    await player.loadSsab(bytes, null, new URL('/assets/Character.ssab', location.href).href);
    await player.addSsab(other, null, baseUrl);
    ```

兄弟パックを登録する名前は、インスタンスパーツが参照する名前、つまりエクスポータが `.ssab` に書き込んだ名前で、ファイル名の拡張子を除いた部分と同じです。`Ringo_tyu.ssab` のインスタンスパーツが再生するアニメーションを持つ `Ringo.ssab` なら `Ringo` です。Rust と C は渡した名前をそのまま使い、名前が違うとそのパーツは何も報告されずに空になります。`loadSsab` と `addSsab` は名前に `null` を渡すとバイト列から読み取ります。兄弟パックは、ツリーが探す `set_animation` の前に登録してください。兄弟パックをロード**前**に登録しておくこともできます。既に持っているパックは走査がスキップします。

Rust と C のこれらの呼び出しはパックを登録するだけで、参照モードのパックのアトラスは読まず、`missing_assets()` も空のままです。[テクスチャを自前で供給する](#supplying-textures-yourself)のとおりに渡すか、Rust ではアトラスのある場所を基準にしたローダーを `load_assets` に渡してください。`loadSsab` と `addSsab` は `baseUrl` を基準にアトラスも読みます。

> [!WARNING] 兄弟パックの登録は、いま再生中のものを変えません
> 再生ツリーは、それを構築したパックに紐づいています。再生中のツリーが使っている名前で新しいパックを登録すると、古いパックは破棄されずに退役します。画面上のものはそのまま再生を続け、差し替えたものは**次の** `set_animation` が構築の元にします。
>
> ロードは別です。`load_ssab`（`ss_player_load_ssab`・`loadSsab`）は新しいパックを選択して再生中のツリーを捨てるので、`set_animation` を呼び直してください。

## テクスチャを自前で供給する { #supplying-textures-yourself }

画像をホスト側が持っている場合（アセットシステムを備えたエンジン、自作アトラス、既に済ませたフェッチ）は、**セルマップではなく画像を指すキー**で渡します。テクスチャマップは**デバイススコープ**なので、同じパックを
5 体で表示してもアップロードは 1 回です。

> [!WARNING] セルマップのハッシュが指すのはスロットであって画像ではありません
> ツールによっては、どのプロジェクトを書き出してもアトラスに `spritemap1.png` という名前を付けるため、別プロジェクトの 2 つのパックが同じセルマップハッシュを要求しながら別のアトラスを意味します。そのハッシュで登録すると 2 つ目のパックは「もう供給済み」に見え、自分のピクセルは捨てられてパーツが 1 つ目のアトラスを描きます。キーは Player に聞いてください。画像そのものを指す値が返ります。`load` で読んだ場合、本当に同じファイルを共有している 2 パックは 1 回のアップロードで済みます。バイト列から登録したパックはパックごとにキーが分かれるので、同じファイルを指す兄弟パックはそれぞれ 1 回ずつアップロードします。

=== "Rust"

    ```rust
    use ssplayer_wgpu::{AlphaMode, Retention};

    // `None` は選択中のパック。兄弟パックごとにその名前で繰り返します。
    for texture in player.textures(None).unwrap_or_default() {
        // `texture.slot` はパック内のスロットの名前。レンダラのキーはこちら。
        let key = player.texture_key(None, texture.slot);

        // あなたが所有する view。Player が GPU テクスチャを所有することはありません。
        renderer.set_texture(&device, key, &view, (width, height), AlphaMode::Straight);

        // ストレートアルファの RGBA8 からアップロードさせることもできます。
        renderer.upload_texture(&device, &queue, key, &rgba, (width, height), Retention::Retain);
    }
    ```

=== "C"

    ```c
    ss_texture_ref_t ref;
    /* NULL は選択中のパック。兄弟パックはそれぞれの名前で同じことを繰り返す */
    for (uint32_t i = 0; i < ss_player_texture_count(player, NULL); i++) {
        if (ss_player_texture_at(player, NULL, i, &ref) != SS_OK || ref.embedded) continue;
        /* <.ssab のディレクトリ>/ref.path は自分で読む。ref.key は既にキー */
        /* 生の RGBA8、width * height * 4 バイト、ストレートアルファ: */
        ss_scene_add_texture(scene, ref.key, rgba, width, height);
        /* あるいはエンコード済み PNG をライブラリにデコードさせる: */
        /* ss_scene_add_texture_png(scene, ref.key, png_bytes, png_len); */
    }
    ```

=== "JavaScript"

    ```js
    // textureRefs / embeddedTextures の各エントリは、供給に使う `key` を持ちます。
    ctx.addTexture(key, rgba, width, height);          // 生の RGBA8
    await ctx.addTextureFromBytes(key, encodedBytes);  // PNG/WebP。ブラウザがデコード
    ctx.addTextureFromBitmap(key, imageBitmap);        // 既にある ImageBitmap
    ```

*何を*供給すべきかはパックに聞きます。各エントリは、アトラスが `.ssab` の中にあるか（embedded — 何もしなくてよい）、エクスポータが**パック自身のディレクトリからの相対**で書いたファイル名かを教えてくれます：

| | Rust | C | JavaScript |
|---|---|---|---|
| 列挙 | `player.textures(pack)` | `ss_player_texture_count` / `ss_player_texture_at` | `player.textureRefs(pack)` |
| 埋め込みバイト列 | `player.embedded_images(pack)` | *(呼び出し不要)* | `player.embeddedTextures(pack)` |

## `File::open` が届かない場所から読む

エクスポートした Godot プロジェクトは `.pck`、Android ビルドは APK、Unreal は `.pak`、ブラウザは `fetch` の向こう側にファイルを持っています。Rust ホストは `load_with` で自前のリーダーを同じ走査に差し込めます：

```rust
player.load_with(&mut my_loader, "res://characters/Ringo.ssab").await?;
```

`AssetLoader` は 8 メソッド（実装するのは `reset_base` / `set_base` / `read` / `supply_texture` / `has_texture` / `warn`、既定の実装があるのは `read_pack` / `texture_key`）で、走査側の契約は固定されテストされています：

1. まず `reset_base()`。1 つのローダーで何度でもロードできるようにするため；
2. `read` には `src` が**そのまま**渡ります。走査はパスを組み立てず、`src` の中身を覗きません；
3. *その後で* `set_base(src)` が 1 回だけ呼ばれ、以降のパスはすべてそこからの**裸の名前**です。

解決するのはあなたの仕事です。手元にあるのがファイルパスなのか URL なのかアーカイブのキーなのかを知っているのはあなただけだからです。各メソッドが何をするかは [`AssetLoader` の rustdoc](https://cri-middleware.github.io/SSPlayerForWgpu/api/ssplayer_wgpu/trait.AssetLoader.html) にあり、Bevy アダプタの [`asset.rs`](https://github.com/cri-middleware/SSPlayerForWgpu/blob/main/libs/ssplayer-bevy/src/asset.rs) が実装の全体例です。`load_with` は `async` なので、ホストがすでに回している executor で動かすか、素のプログラムなら `pollster::block_on` で待ってください。

> [!NOTE] 代わりに `std::fs` を使わないでください
> wasm32 でもコンパイルは通り、実行時に失敗します。アーカイブ内のファイルも開けません。この継ぎ目はまさにその 2 つのために存在します。

### ブラウザでは { #in-a-browser }

Web の Face は URL の解決を自分で行うので、差し替えるのは `fetch` だけです。`load` に `read(url)` を渡すと、走査が求めるファイル（`.ssab`、そのアトラス、兄弟パック）はすべてそちらから取られます。渡されるのは、fetch なら使ったはずの絶対 URL です。`ArrayBuffer`・`Uint8Array`・`Blob` のどれかを返し、持っていないファイルには `null` を返します。

ドロップされたフォルダはこの形で再生します。中身を自分で決めた URL の下に並べ、そこから読み込みます。

```js
let drops = 0;

async function playDropped(dropped) {   // ドロップイベントから得た [{ path, file }, …]
  // ドロップごとに base を分ける。アトラスは URL で識別されるので、
  // 同じ base に 2 つ目のフォルダを置くと、同名のアトラスが読み込み済みと見なされ、1 つ目の絵で描かれる。
  const base = new URL(`dropped/${++drops}/`, location.href);
  const files = new Map(dropped.map(({ path, file }) => [new URL(path, base).href, file]));
  await player.load(new URL('Ringo/Ringo.ssab', base).href, (url) => files.get(url));
}
```

`loadSsab`・`addSsab`・要素の `loadSrc` も、最後の引数に同じ `read` を取ります。<a href="https://cri-middleware.github.io/SSPlayerForWgpu/demo/" target="_blank" rel="noreferrer">WebGPU デモ</a>は、ドロップされたフォルダをこの方法で再生しています。

## 次に読む

* [マスク](./masks.md) — 描画のうち唯一、描画ターゲットに依存するもの
* [デバイスロスト](./device-loss.md) — GPU が消えたとき、上記すべてがどうなるか
* [アセットの準備](../start/assets.md) — そもそも `.ssab` を作る話
