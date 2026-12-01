# テクスチャ差し替え

**セルマップ**がバインドするテクスチャ（アトラス丸ごと）を、`.ssab` を触らずにプログラムから差し替えます。これがアバターの着せ替えのための経路です — 衣装変更、パレット差し替え、動的な表情。元と**同じレイアウト**の別アトラスを用意して実行時にバインドすれば、そのセルマップを使うすべてのパーツがそれを反映します。

これは**プレイヤー側のオーバーライド**であり、[パーツオーバーライド](./part-overrides.md)とは別物です — あちらは*1 つのパーツ*が描くものを変え、こちらは*テクスチャ丸ごと*を差し替えます。

## 差し替え対象の指定

テクスチャは**セルマップ名**（SpriteStudio の名前、`.ssce` 拡張子なし）か、**TextureChange の差し先**（エディタの**テクスチャ変更**属性（TextureChange）のキーがパーツに切り替えさせるテクスチャ。下のヒント参照）のファイル名で指定します。どちらも描画が解決に使う名前で、どちらも列挙できるので、ハードコードせずに UI で選択肢を提示できます。パックを指定しなければ**メインパック**が選ばれます。

=== "Rust"

    ```rust
    for name in player.replaceable_cellmap_names(None).unwrap_or_default() {
        // "common", "Clothes", "spritemap1.png" … セルマップと TextureChange の差し先の両方
    }
    ```

=== "C"

    ```c
    uint32_t n = ss_player_cellmap_texture_count(player, /* pack */ NULL);
    for (uint32_t i = 0; i < n; i++) {
        const char *name = ss_player_cellmap_texture_name(player, NULL, i);
    }
    ```

=== "JavaScript"

    ```js
    const names = player.replaceableCellmapNames(null);  // string[]
    ```

=== "Bevy"

    ```rust
    // Bevy には名前を列挙する呼び出しがありません。セルマップ名は SpriteStudio プロジェクトの
    // もの（`.ssce` なし）を、TextureChange の差し先には画像のファイル名を使ってください。
    ```

## 差し替えと復元

Rust と C では、差し替えテクスチャはロード済みアトラスと同じ straight-alpha RGBA8 で、GPU へ渡す途中で premultiplied 化されます。JavaScript では、ブラウザにデコードさせるエンコード済みバイト列か、premultiplied な `ImageBitmap` を渡します。**復元**はセルマップを元のアトラスに指し直すだけで — 元アトラスには一切触れていないため、再ロードは発生しません。

パックに無い名前や、キャラクターが持っていないパックは拒否され、何も変わりません（Rust は `InvalidParameter`、C は `SS_ERROR_INVALID_ARGUMENT`、JavaScript は reject、Bevy は警告）。差し替えていないセルマップの復元は成功し、何も変わりません。Rust の `restore_cellmap_texture` は、そのときも未知の名前のときも `None` を返します。

下の `Clothes` はご自身のパックのセルマップの代わりで、`rgba` は差し替える画像です。元のアトラスと同じ大きさ（ここでは `1024 × 1024`）の、ストレートアルファの RGBA8 にしてください。

=== "Rust"

    ```rust
    // メインパックの "Clothes" セルマップを差し替える。
    player.set_cellmap_texture(None, "Clothes", &rgba, 1024, 1024)?;

    // …あとで元に戻す。
    player.restore_cellmap_texture(None, "Clothes");

    // 現在オーバーライドされているか？
    let swapped = player.is_cellmap_overridden(None, "Clothes");
    ```

    GPU テクスチャを自前で持つエンジンはピクセルコピーを省けます。セルマップの private key を取得し、自分の `TextureView` をそのキーで登録してください。

    ```rust
    use ssplayer_wgpu::AlphaMode;

    let key = player.override_cellmap_texture_key(None, "Clothes").unwrap();
    renderer.set_texture(&device, key, &view, (1024, 1024), AlphaMode::Straight);
    ```

=== "C"

    ```c
    /* rgba = width*height*4 の straight-alpha バイト列。 */
    ss_player_set_cellmap_texture(player, /* pack */ NULL, "Clothes", rgba, 1024, 1024);

    /* rgba に NULL を渡すと元に戻る（width/height は無視される）。 */
    ss_player_set_cellmap_texture(player, NULL, "Clothes", NULL, 0, 0);

    bool swapped = ss_player_is_cellmap_overridden(player, NULL, "Clothes");
    ```

=== "JavaScript"

    ```js
    // エンコード済みバイト列（PNG）から、ブラウザにデコードさせる：
    await player.setCellmapTextureFromBytes(null, 'Clothes', bytes);

    // …または、既にある premultiplied な ImageBitmap から
    // （createImageBitmap(blob, { premultiplyAlpha: 'premultiply' })）：
    player.setCellmapTexture(null, 'Clothes', imageBitmap);

    player.restoreCellmapTexture(null, 'Clothes');
    const swapped = player.isCellmapOverridden(null, 'Clothes');
    ```

=== "Bevy"

    ```rust
    use ssplayer_bevy::SsCellmapTextures;
    use bevy::image::ImageLoaderSettings;
    use bevy::platform::collections::HashMap;

    // 非 sRGB で読む。Player はアトラスのバイト列をそのまま扱いますが、Bevy は指定が
    // 無いと PNG を sRGB として読むため、衣装が暗く描かれます。
    let sailor = asset_server.load_builder().with_settings(|s: &mut ImageLoaderSettings| s.is_srgb = false).load("sailor.png");

    // コンポーネントを挿入（または編集）する。まだロード中の画像は、準備できたフレームで
    // 適用されるので、直前にリクエストしたばかりのハンドルでも問題ありません。
    let mut overrides = HashMap::new();
    overrides.insert("Clothes".to_string(), sailor);
    commands.entity(character).insert(SsCellmapTextures { overrides });

    // エントリを（あるいはコンポーネントごと）削除すると元に戻ります。
    ```

差し替えは**キャラクター単位**の衣装です。同じパックを再生する別キャラクターは影響を受けず、インスタンスパーツのサブアニメ（自分のパックを再生する）にも伝搬しません — そちらにも効かせたいなら、パック名に `None` / `NULL` / `null` ではなくそのパックの名前を渡してください。名前はファイル名の拡張子を除いた部分で、`Ringo_tyu.ssab` のインスタンスパーツが再生するアニメーションを持つ `Ringo.ssab` なら `Ringo` です（メインパックにしか届かない Bevy ではできません）。

## 注意点

> [!NOTE] `set_cellmap_texture` と `set_part_cell_override`
>
> 紛らわしい 2 種類の差し替えです。**`set_cellmap_texture`** は*セルマップのテクスチャ丸ごと*を差し替えます — そのセルマップを描く全パーツが一度に変わり、各セルの位置は保たれます。
> [**`set_part_cell_override`**](./part-overrides.md#cell) は*1 つのパーツが描くセルそのもの*をパーツ単位で変えます。衣装の色替えは前者、片手だけ別の武器を持たせるのは後者です。

> [!WARNING] 同じサイズ・同じレイアウト
>
> ランタイムの UV は**元の**セルマップのピクセル空間のままで、プレイヤーはバインドしたテクスチャのサイズで正規化します。したがって解像度が異なる差し替えは別の領域をサンプルしてしまうので、元と**同じサイズ・同じセルレイアウト**のアトラスに差し替えてください。

> [!TIP] TextureChange の差し先を差し替える
>
> オーサリングされた**テクスチャ変更**（TextureChange）のキーが効いているパーツは、そのフレームだけ別のハッシュでバインドされます。セルマップ名を差し替えてもそのフレームには届かないので、TextureChange の差し先を差し替えたいなら、上の列挙に現れる **そのファイル名**（`…​.png` のエントリ）を指定してください。

Rust と C では差し替えは**次の update** で GPU に届きます — borrow model はそれまでプレイヤーにデバイスを貸さないためで、差し替えは次フレームから見えます。別のアニメーションを選択しても維持されます。差し替えは現在のアニメーションツリーではなくキャラクターに紐づくためです。

差し替えテクスチャはキャラクターより長く生きるレンダラが持ちます。C と JavaScript でキャラクターを破棄したとき、Bevy で despawn したときは一緒に解放されます。Rust では、プレイヤーを捨てる前に復元して update を 1 回走らせないと、登録されたまま残ります。

> [!NOTE] デバイスロストのあと
>
> Rust（`set_cellmap_texture`）と C の経路では Player がピクセルを保持するので、差し替えは自動で戻ります。自分で登録したテクスチャ（Rust Face の `TextureView`、JavaScript の `ImageBitmap` やバイト列）は保持されません。デバイスを復旧したら差し替えをもう一度行ってください。`<ss-player-webgpu>` はデバイスを復旧しますが、差し替えは再適用しません。

## 次に読む

* [パーツオーバーライド](./part-overrides.md) — *1 つのパーツ*が描くものを変える
* [ロードとアセット](./loading.md) — パック自身のアトラスがどこから来るか
