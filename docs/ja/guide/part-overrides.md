# パーツオーバーライド

オーバーライドは、`.ssab` に触れずに、アーティストがオーサリングした内容の上から 1 つの[パーツ](https://cri-middleware.github.io/SpriteStudio-Docs/ja/sdk/glossary/#-制作---spritestudio-側)の描画を変更します。**表示**・**セル**・**カラー**の 3 種類と、パーツの現在位置を読む機能があります。

よくある用途：武器の差し替え、被弾時の赤点滅、アクセサリを隠す、ボーンに HP バーを追従させる。Bevy にはどれもありません。Bevy では[キャラクター全体の tint とアルファ](#whole-character-tint-and-alpha)を使います。

## パーツを指定する

どのオーバーライドにも**名前指定**と**インデックス指定**の 2 形態があります。やることは同じで、インデックス版は探索を省きます。

=== "Rust"

    ```rust
    let index = player.find_part_index("body").expect("そのパーツは無い");
    player.set_part_visibility_override_by_index(index, true, false);
    ```

=== "C"

    ```c
    int32_t index = ss_player_find_part_index(player, "body");
    ss_player_set_part_visibility_override_by_index(player, (uint32_t)index, true, false);
    ```

=== "JavaScript"

    ```js
    const index = player.findPartIndex('body');
    player.setPartVisibilityOverrideByIndex(index, true, false);
    ```

インデックスは `set_animation` のときに**一度だけ**引いて保持してください。名前の照合はハッシュですが、探索自体はパーツ列を歩きます。パックが持つものは `part_names()` / `ss_player_part_name`（0 から null が返るまで、または `ss_player_part_count` まで歩きます）/ `partNames()` で列挙できます。

## 表示

```
set_part_visibility_override(part, hide, cascade)
```

リグで効いてくるのが `cascade` です。これを付けると、強制非表示がそのパーツの子孫にも伝播します（上腕だけでなく腕全体）。**キーフレームによる非表示は決してカスケードしないので、サブツリーを隠す方法はこれだけです。** クリアする（`clear_part_visibility_override` / `ss_player_clear_part_visibility_override` / `clearPartVisibilityOverride`）とアーティストの制御に戻ります。

ほかのオーバーライドと同じく、効くのは次の update からです。それより前に読んだ `is_part_hidden` は、直前の update が組んだフレームを返します。

## セル { #cell }

パックが持つ任意のセルマップの別セルに差し替えます。`weapon`・`items`・`sword_02` は、ご自身のパックのパーツ・セルマップ・セルの代わりです：

=== "Rust"

    ```rust
    use ssplayer_wgpu::OverridePriority;

    player.set_part_cell_override("weapon", "items", "sword_02", OverridePriority::Permanent)?;
    player.clear_part_cell_override("weapon")?;
    ```

=== "C"

    ```c
    /* priority: 0 = 次のキーフレームまで, 1 = 次のアニメーションまで, 2 = 恒久 */
    ss_player_set_part_cell_override(player, "weapon", "items", "sword_02", 2);
    ss_player_clear_part_cell_override(player, "weapon");
    ```

=== "JavaScript"

    ```js
    player.setPartCellOverride('weapon', 'items', 'sword_02', 2 /* 恒久 */);
    player.clearPartCellOverride('weapon');
    ```

`cellmap_names()` と `cell_names(cellmap)`（C ではインデックスで `ss_player_cellmap_name` / `ss_player_cell_name`、JavaScript では `cellmapNames()` / `cellNames(cellmap)`）で選択肢を列挙できるので、UI にハードコードせずに提示できます。

セルマップがバインドする*テクスチャ*そのものを差し替える（1 パーツのセルではなく、そのセルマップを使う全パーツにまたがる衣装・パレット変更）には、[テクスチャ差し替え](./texture-replacement.md)を参照してください。

## カラー

カラーオーバーライドは、エディタの**パーツカラー**属性がすることを実行時に行います。RGBA 値・**ブレンド演算**・**優先度**の 3 つで、パーツ全体に 1 色か、四隅ごとに 1 色（グラデーション）かの 2 形態があります。`cape` はご自身のパックのパーツの代わりです。

=== "Rust"

    ```rust
    use ssplayer_wgpu::{BlendOp, OverridePriority};

    // 0xRRGGBBAA
    player.set_part_color_override("body", 0xff0000_80, BlendOp::Mix, OverridePriority::Permanent)?;

    // 四隅。それぞれ [r, g, b, a]。順序は左上・右上・左下・右下
    let corners = [[255, 0, 0, 255], [255, 0, 0, 255], [0, 0, 255, 255], [0, 0, 255, 255]];
    player.set_part_color_override_corners("cape", corners, BlendOp::Mix, OverridePriority::Permanent)?;

    player.clear_part_color_override("body")?;
    player.clear_all_part_overrides();
    ```

=== "C"

    ```c
    /* rgba, blend_op（0 = mix）, priority（2 = 恒久） */
    ss_player_set_part_color_override(player, "body", 0xff000080u, 0, 2);
    /* corners: 16 バイト、4 x [r, g, b, a]。左上・右上・左下・右下 */
    const uint8_t corners[16] = { 255, 0, 0, 255,  255, 0, 0, 255,  0, 0, 255, 255,  0, 0, 255, 255 };
    ss_player_set_part_color_override_corners(player, "cape", corners, 0, 2);
    ss_player_clear_part_color_override(player, "body");
    ss_player_clear_all_part_overrides(player);
    ```

=== "JavaScript"

    ```js
    player.setPartColorOverride('body', 0xff000080, 0 /* mix */, 2 /* 恒久 */);
    const corners = new Uint8Array([255, 0, 0, 255, 255, 0, 0, 255, 0, 0, 255, 255, 0, 0, 255, 255]);
    player.setPartColorOverrideCorners('cape', corners, 0, 2);
    player.clearPartColorOverride('body');
    player.clearAllPartOverrides();
    ```

### ブレンド演算と優先度 { #blend-op-and-priority }

**ブレンド演算**は色とテクセルの合成方法です。**優先度は「どちらが勝つか」ではなく「どれだけの期間生きるか」**を決めます。ここは最初に読むと取り違えやすいところです。

| ブレンド演算（エディタの名前） | Rust | 数値（C / JS） |
|---|---|---|
| ミックス | `BlendOp::Mix`（既定） | `0` |
| 乗算 | `BlendOp::Mul` | `1` |
| 加算 | `BlendOp::Add` | `2` |
| 減算 | `BlendOp::Sub` | `3` |

| 優先度 | Rust | 数値 | いつまで生きるか |
|---|---|---|---|
| 次のキーフレームまで | `OverridePriority::OverwriteOnNextKeyframe` | `0` | アニメーションがその属性の次のキーに届くまで。届いた時点で破棄され、ループしても戻りません（そのキーが無ければ、そのアニメーションの間は残ります） |
| 次のアニメーションまで | `OverridePriority::HoldUntilNextAnimation`（既定） | `1` | `set_animation` で別のアニメーションが選ばれるまで（トラック 0 のクロスフェードでは消えません） |
| 恒久 | `OverridePriority::Permanent` | `2` | パックが変わるまで。`set_animation` もクロスフェードも跨いで残ります |

衣装の選択なら `Permanent`、モーションと共に終わる状態なら `HoldUntilNextAnimation`、アニメーションが何か言った瞬間に譲るべき微調整なら `OverwriteOnNextKeyframe` を選びます。

オーバーライドにはアニメーションが要ります。`set_animation` の後で呼び、前には呼ばないでください。別のアニメーションへの `set_animation` は表示のオーバーライドをすべて消し、カラーとセルのオーバーライドも `Permanent` 以外はすべて消します。すでに選んでいるアニメーションを選んでも、何も消えません。

> [!NOTE] オーバーライドが届くパーツ
>
> カラーは Normal パーツだけ、セルは Normal パーツと Mask パーツ、表示はどのパーツにも効きます。それ以外の種類のパーツ（NULL・メッシュ・インスタンスなど）にカラーやセルを設定しても呼び出しは成功しますが、描画は変わりません。どのオーバーライドも、インスタンスパーツの中のサブアニメーションには届きません。サブアニメーションのパーツはパーツ一覧に無いので、名前も解決されません。Ringo では `body`・`apple`・目・鼻・眉が Normal パーツで、`head`・耳・手・足・しっぽは Mesh パーツです。

## キャラクター全体の tint とアルファ { #whole-character-tint-and-alpha }

オーバーライドはパーツ単位です。キャラクター全体には、探索コストのかからない 2 つの制御があります。
Player が元々書いているパーツ単位のプリミティブに相乗りするためです。

=== "Rust"

    ```rust
    player.set_alpha(0.5);       // 0..1。キャラクター全体に乗算
    player.set_tint(0x80c0ff);   // 0xRRGGBB
    ```

=== "C"

    ```c
    ss_player_set_alpha(player, 0.5f);
    ss_player_set_tint(player, 0x80c0ffu);
    ```

=== "JavaScript"

    ```js
    player.setAlpha(0.5);
    player.setTint(0x80c0ff);
    ```

=== "Bevy"

    ```rust
    playback.alpha = 0.5;
    playback.tint = 0x80c0ff;
    ```

どちらも、描かれる各パーツに乗算されます。アルファの場合、これは**パーツごと**に掛かるということです。2 つのパーツが重なる箇所では奥のパーツが手前のパーツ越しに透けて見え、キャラクターの左右半分を 0.5 にすると重なりは 0.75 になります。キャラクターを 1 枚の絵としてフェードさせるには、ターゲットの **group alpha** をオンにします：

=== "Rust"

    ```rust
    scene.set_group_alpha(true);   // 加えて scene.encode_offscreen を毎フレーム呼ぶ
    ```

=== "C"

    ```c
    ss_scene_set_group_alpha(scene, true);
    ```

=== "JavaScript"

    ```js
    surface.setGroupAlpha(true);
    ```

=== "Bevy"

    ```rust
    app.insert_resource(SsSceneSettings { group_alpha: true });
    ```

するとアルファが 1 未満のキャラクターは、不透明のまま専用のレイヤーに描かれ、描画順の自分の位置で、自分のアルファで 1 回だけ合成されます。コストは、フェード中のキャラクター 1 体につき 1 フレームあたりレンダーパス 1 つとターゲット全面への合成 1 回、そして同時にフェードしている 1 体ごとにターゲットと同じ大きさのレイヤー 1 枚（1920×1080 で約 8 MiB）です。数は統計の `group_layers` で分かります。アルファ 1 のキャラクターにコストはかからず、group alpha をオフにするとレイヤーは解放されます。

レイヤーの中では、パーツはキャラクターの背後ではなく透明に対してブレンドされます。そのため Add・Mul・Screen のパーツはキャラクター自身のパーツとだけ合成され、下にキャラクターの何も無い Mul のパーツは黒になります。マスクはこれまでどおりキャラクターの中で切り抜きます。

Rust Face では、レイヤーを描くのは `encode_offscreen` です。これを呼ばないシーンは group alpha オフのときと同じくパーツごとにフェードし、ホストが呼び始めた最初のフレームも同様です。

## パーツのトランスフォームを読む { #reading-a-parts-transform }

「いま手はどこにあるか」（武器や UI マーカー、パーティクルの発生源を追従させたい）：

=== "Rust"

    ```rust
    if let Some(m) = player.part_transform("hand_r") {
        // [m00, m01, m10, m11, tx, ty] — アニメーションローカル空間の 2D アフィン
    }
    ```

=== "C"

    ```c
    float m[6];
    if (ss_player_part_transform(player, "hand_r", m) == SS_OK) { /* ... */ }
    ```

=== "JavaScript"

    ```js
    const m = player.partTransform('hand_r');   // [m00, m01, m10, m11, tx, ty]
    ```

この数値について 3 つ：

* **2D アフィンの 6 要素**で、`ssplayer-webgl` の `getPartTransform` と同じ形です。SpriteStudio Player for Web の WebGL パッケージから移植したコードはそのまま読めます；
* **アニメーションローカルの Y-down 空間**です。キャラクター自身の `set_transform` も、ターゲットの投影も適用されていません。合成は自分で行います — だからこそ、結果を自分の UI が生きている空間に置けます；
* update の**後**に読んでください。update が生成したフレームを表す値です。非表示のパーツも、「そこにあったはずの位置」を返します。

> [!WARNING] メッシュ（スキン）パーツには直接追従できません
>
> 上の `hand_r` がまさに罠です。**ボーンにバインドされたメッシュパーツ**（手や顔などの変形パーツ）は、頂点がボーンのスキニングで描かれる一方、パーツ*自身*の変換はセットアップ時のノード位置（多くはキャラクターのルート付近）に留まります。そのため、こうしたパーツに対する `part_transform` は絵ではなくルート付近を返し、追従させた対象はルートに吸い寄せられます。
>
> メッシュパーツの位置に追従させたいときは、SpriteStudio 側でその位置に **NULL** か **ボーンポイント** のパーツを 1 つ置き、そのパーツに追従させてください。ボーンやジョイントのパーツでも同様です
> — いずれも描画される頂点が実際に追う変換を持っています。
>
> どのパーツが該当するかを問い合わせれば、「追従先」ピッカーで注意表示や淡色化ができます。**リジッド**（変形のみ）メッシュは正常に追従でき `false` を返します（メッシュ以外のパーツも同様）。
>
> === "Rust"
>
>     ```rust
>     if player.is_part_skinned_mesh("hand_r") == Some(true) {
>         // 手の近くの NULL／ボーンパーツに追従させる
>     }
>     ```
>
> === "C"
>
>     ```c
>     /* 1 = スキン, 0 = 正常に追従, -1 = そのパーツは無い */
>     if (ss_player_is_part_skinned_mesh(player, "hand_r") == 1) { /* 警告 */ }
>     ```
>
> === "JavaScript"
>
>     ```js
>     if (player.isPartSkinnedMesh('hand_r')) { /* 警告 */ }
>     ```

## パーツに追従させる

追従用のオブジェクトを取り付ける、という仕組みはありません。プレイヤはパーツの姿勢を**渡す**だけで、それを使って自分の対象を毎フレーム置くのは**あなた**です。これは意図的で、同じ読み取り値で DOM オーバーレイにも、別 canvas にも、自前の描画パスの矩形にも追従させられ、プレイヤはシーングラフではなくレンダラのままでいられます。ルールは 2 つ: **update の後**に読むこと、そして**自分の空間へ合成する**こと。

`part_transform` は**アニメーションローカル・Y-down** 空間の 6 要素アフィンです。画面に届かせるには、レンダラと同じ 2 つの変換 — プレイヤ自身の配置、次に投影 — を通します:

```
画面  ←  投影  ←  プレイヤの set_transform  ←  part_transform
```

パーツのピボットは並進の対 `(tx, ty)` — 6 数字の最後の 2 つです。

> [!NOTE] 姿勢に skew は含まれません
> パーツの **skew**（SpriteStudio のせん断）はパーツ単位の頂点変形で、そのパーツ自身の描画ジオメトリに適用され、ノードのトランスフォームには乗りません。また子パーツにも継承されません。したがって
> `part_transform` はパーツの位置・回転・スケールを返しますが、せん断は決して含まれず、せん断された親の配下のパーツに追従させても、追従対象自体はせん断されません。skew がツリーを下へ伝搬しない
> SpriteStudio エディタの挙動と一致します。

### WebGPU canvas 上で — DOM マーカー

組み込みの surface はアニメーションを中央に置き、**1 world 単位 = 1 バッキングピクセル・Y は下向き**（反転なし）で写します。よって world 点は canvas 上の *ボックスの半分 ＋ その点* に落ち、canvas に重ねた DOM 要素は
device-pixel-ratio で割るだけで済みます:

```js
// NULL／ボーン／ジョイントパーツは絵に追従しますが、skinned メッシュは追従しません（上の警告参照）。
// だからここでは `hand_r` ではなく手のチェーンのボーンに追従させています。
const PART = 'bone_14';
const dpr = window.devicePixelRatio || 1;
const s = 0.6, ox = 0, oy = 120 * dpr;   // プレイヤの配置: setTransform(ox, oy, s, s, 0)
player.setTransform(ox, oy, s, s, 0);

let last = performance.now();
function frame(now) {
  const dt = Math.min((now - last) / 1000, 0.05);   // 秒。rAF が渡すのはミリ秒
  last = now;
  surface.frame(dt);                     // まず update + draw
  const m = player.partTransform(PART);  // [m00, m01, m10, m11, tx, ty] — アニメーションローカル・Y-down
  if (m.length) {                       // 不明なパーツでは null ではなく空の配列
    const wx = s * m[4] + ox;            // プレイヤの配置を合成（ここでは回転なし）
    const wy = s * m[5] + oy;
    // world -> canvas CSS ピクセル: ボックス中心 ＋ その点、を dpr で割る。Y-down、反転なし。
    marker.style.left = canvas.clientWidth  / 2 + wx / dpr + 'px';
    marker.style.top  = canvas.clientHeight / 2 + wy / dpr + 'px';
  }
  requestAnimationFrame(frame);
}
requestAnimationFrame(frame);
```

canvas のバッキングサイズが CSS サイズ × `devicePixelRatio`（`canvas.width = Math.round(canvas.clientWidth * dpr)`）であること、そして `marker` が canvas と同じ位置指定ボックスの中で `position: absolute` であることを前提にしています。

`setTransform` を一度も呼ばなければ、プレイヤは中央・等倍なので `wx = m[4]`, `wy = m[5]` に単純化されます。

<a href="https://cri-middleware.github.io/SSPlayerForWgpu/demo/part-follow.html" target="_blank" rel="noreferrer">part-follow デモ</a>が Ringo でまさにこれを動かします: パーツを選ぶとマーカーが追従し、skinned パーツには印が付きます。

### 自前の描画パスで — native / C

投影とビューポートは既にあなたが持っているので、surface 固有の処理はありません: 投影 × プレイヤのルート変換
× パーツアフィン を掛け合わせ（`SSScene` がしているのと同じ）、その結果でマーカーのジオメトリを置きます。
6 数字はどの Face でも同じ `[m00, m01, m10, m11, tx, ty]` で、`ss_player_part_transform` はそれを `float[6]` に書き込みます。

### Bevy

Bevy では提供していません。Bevy アダプタは配置・再生・イベントは露出しますが、パーツ単位の姿勢も上のオーバーライドも出していないため、パーツ追従の経路はありません。

## 次に読む

* [イベントとユーザーデータ](./events.md) — 「アニメーションの動きに反応する」のもう半分
* [モーションブレンディング](./motion-blending.md) — パーツではなくアニメーション同士のブレンド
