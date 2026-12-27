use super::*;

/// `INFINITY_RESOURCE_PATH` or the shipped root.
fn resource_dir() -> std::path::PathBuf {
    super::resource_path()
}

#[test]
fn test1() {
    let resource = resource_dir();
    if !resource.is_dir() {
        panic!("Resource directory doesn't exist: {}", resource.display());
    }
    let analyzer = ChineseAnalyzer::load(resource)
        .unwrap_or_else(|status| panic!("Failed to load ChineseAnalyzer: {status}"));
    let queries = vec![
        r#"graphic card"#,
        r#"graphics card"#,
        r#"南京市长江大桥"#,
        r#"小明硕士毕业于中国科学院计算所，后在日本京都大学深造"#,
        r#"会徽整体形似运动中的羽毛球，球头绑带部分演化为“城墙”的图形元素，极具南京的地域特征，凸显出举办地的历史底蕴和人文气息。尾羽部分图形则巧妙融入了举办年份“2018”和南京的首字母“NJ”，结合中国传统书法笔触的表现形式，传递出羽毛球运动的速度感。会徽红黑配色鲜艳明快，契合了体育运动的活力与朝气[3]2018年世界羽毛球锦标赛吉祥物南京羽毛球世锦赛吉祥物2018年道达尔羽毛球世锦赛吉祥物在南京发布。造型简洁、形态生动、富有亲和力的“羽宝”拔得头筹，成为2018年世界羽毛球锦标赛吉祥物。比赛将于7月30日在宁举行，赛程7天，预计近340名顶尖运动员参赛。吉祥物“羽宝”头部由羽毛球外形变化而来，手持球拍，拟人化的设计再现了羽毛球运动员比赛时的接击球动作，胸前佩戴的梅花造型的金牌，代表着在南京举办的世锦赛将向世界献上精彩的羽毛球盛宴。同时黄蓝两色为主色调，在视觉冲击中体现了羽毛球运动动静转换的速度感和竞技魅力[6]2018年世界羽毛球锦标赛抽签结果7月17日，2018年南京羽毛球世锦赛抽签出炉。男单中国获得满额席位，石宇奇、谌龙、林丹和黄宇翔全部被分到了上半区。"#,
        r#"周末我和朋友一起去“电子城”，想挑选一些新的“电脑配件”。那里有各种各样的“hardware”，如“motherboard”、“graphics card”等。我们还看到了一些很“awesome”的“peripheral devices”，像“keyboard”和“mouse”。我朋友说他需要一个新的“power supply”，而我则对那些“high-tech”的“storage devices”比较感兴趣。逛了一会儿后，我们都买到了自己心仪的东西，然后就“happily”回家了。"#,
    ];

    let mut analyzer2 = analyzer.clone();
    analyzer2.set_cut_grain(CutGrain::Fine);

    for query in &queries {
        let terms = analyzer.analyze(query);
        assert!(!terms.is_empty(), "no coarse terms for input: {query}");
        assert!(
            terms.iter().all(|term| !term.text.is_empty()),
            "empty coarse term for input: {query}"
        );

        let terms2 = analyzer2.analyze(query);
        assert!(!terms2.is_empty(), "no fine terms for input: {query}");
        assert!(
            terms2.iter().all(|term| !term.text.is_empty()),
            "empty fine term for input: {query}"
        );
    }
}

/// A morpheme from the second or later chunk must point into the original
/// text, not into the first chunk.
///
/// `tokenize` cuts the input at `MECAB_LIMIT_PARSE_LENGTH` bytes and
/// analyses each slice on its own; the per-slice offsets were appended
/// without the chunk's base, so every morpheme past the first chunk pointed
/// back into chunk 0. `analyze` slices the original text with that offset,
/// so long Japanese text came back as the wrong words (and could panic when
/// the offset was not a char boundary).
#[test]
fn mecab_morpheme_offsets_are_rebased_onto_the_whole_input() {
    let root = resource_dir();
    if !root.is_dir() {
        panic!(
            "Resource directory {} not available; the analyzer cannot be loaded",
            root.display()
        );
    }
    let analyzer = crate::mecab::JapaneseAnalyzer::load(&root).expect("load ipadic");
    // A two-byte character repeated so the first chunk ends exactly on
    // `MECAB_LIMIT_PARSE_LENGTH`, then a distinctive word in the second.
    let filler = "é".repeat(8192 / 2);
    let input = format!("{filler}東京大学");
    assert_eq!(filler.len(), 8192);

    let morphemes = analyzer.engine.tokenize(&input);
    // Every offset must identify the same bytes it claims to: slice the
    // original text and check the word appears intact.
    let tail: Vec<&str> = morphemes
        .iter()
        .map(|m| &input[m.start..m.start + m.length])
        .collect();
    // The distinctive word is the only morpheme that can contain 東京. With
    // a chunk-relative offset the second slice is addressed in chunk 0 and
    // comes back as filler characters instead, so this word never appears.
    assert!(
        tail.iter()
            .any(|t| t.starts_with("東京") || t.starts_with("大学")),
        "the second chunk's word must be sliced out of the original text"
    );
}
