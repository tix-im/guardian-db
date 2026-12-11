//! Unit tests for the full-text core: evaluator (a) vs tantivy result sets,
//! per-row BM25 vs tantivy scores, delta shadowing, payload identity and
//! rebuild, persistence, and the parser.

use super::engine::doc_view;
use super::query::{FtsQuery, Leaf, ParseOptions, Plan, parse_query};
use super::*;
use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

const VOCAB: &[&str] = &[
    "alpha", "alps", "beta", "bet", "gamma", "gammon", "delta", "delt", "eps", "zeta", "eta",
    "theta",
];

fn lex(word: &str, positions: &[u16]) -> Lexeme {
    Lexeme {
        word: word.to_string(),
        positions: positions.to_vec(),
    }
}

/// A random single-field document: random words at random positions, a few
/// positionless lexemes, and sometimes nothing at all.
fn random_doc(rng: &mut fastrand::Rng) -> FtsDoc {
    if rng.u8(..10) == 0 {
        return FtsDoc::single(Vec::new());
    }
    let len = rng.usize(1..14);
    let positionless = rng.u8(..6) == 0;
    let mut raw: Vec<(String, Vec<u16>)> = Vec::new();
    for pos in 1..=len as u16 {
        let w = VOCAB[rng.usize(..VOCAB.len())];
        raw.push((w.to_string(), if positionless { vec![] } else { vec![pos] }));
    }
    let merged = crate::text::analyzer::merge_lexemes(raw);
    FtsDoc::single(
        merged
            .into_iter()
            .map(|(word, positions)| Lexeme {
                word,
                positions: if positionless { vec![] } else { positions },
            })
            .collect(),
    )
}

fn random_word(rng: &mut fastrand::Rng) -> String {
    if rng.u8(..8) == 0 {
        "missing".to_string()
    } else {
        VOCAB[rng.usize(..VOCAB.len())].to_string()
    }
}

fn random_leaf(rng: &mut fastrand::Rng) -> Leaf {
    match rng.u8(..10) {
        0..=3 => Leaf::Term(random_word(rng)),
        4..=6 => {
            let n = rng.usize(2..4);
            let mut off = 0usize;
            let mut terms = Vec::new();
            for _ in 0..n {
                terms.push((off, random_word(rng)));
                off += rng.usize(0..3);
            }
            terms.sort();
            terms.dedup();
            if terms.len() == 1 {
                Leaf::Term(terms.pop().unwrap().1)
            } else {
                Leaf::Phrase(terms)
            }
        }
        7..=8 => {
            let w = random_word(rng);
            let n = rng.usize(1..=w.len().min(3));
            Leaf::Prefix(w[..n].to_string())
        }
        _ => {
            let mut w: Vec<char> = random_word(rng).chars().collect();
            let d = rng.u8(..=2);
            if rng.bool() && w.len() > 2 {
                w.swap(0, 1);
            } else if rng.bool() {
                w.push('x');
            }
            Leaf::Fuzzy(w.into_iter().collect(), d)
        }
    }
}

fn random_query(rng: &mut fastrand::Rng, depth: u32) -> FtsQuery {
    if depth == 0 || rng.u8(..3) == 0 {
        return FtsQuery::Leaf {
            field: None,
            leaf: random_leaf(rng),
        };
    }
    match rng.u8(..5) {
        0 => FtsQuery::And(
            (0..rng.usize(2..4))
                .map(|_| random_query(rng, depth - 1))
                .collect(),
        ),
        1 => FtsQuery::Or(
            (0..rng.usize(2..4))
                .map(|_| random_query(rng, depth - 1))
                .collect(),
        ),
        2 => FtsQuery::Not(Box::new(random_query(rng, depth - 1))),
        3 => FtsQuery::Boost(
            Box::new(random_query(rng, depth - 1)),
            [0.5f32, 2.0, 3.5][rng.usize(..3)],
        ),
        _ => FtsQuery::And(vec![
            random_query(rng, depth - 1),
            FtsQuery::Not(Box::new(random_query(rng, depth - 1))),
        ]),
    }
}

fn ram_index(delta_commit_rows: usize) -> Arc<FtsIndex> {
    let mut opts = FtsIndexOptions::new(vec!["lex".into()], TsConfig::English, 7);
    opts.delta_commit_rows = delta_commit_rows;
    FtsIndex::open(opts).unwrap()
}

type Corpus = BTreeMap<String, Option<FtsDoc>>;

fn reconcile_corpus(idx: &FtsIndex, corpus: &Corpus) -> ReconcileOutcome {
    let rows: Vec<ViewRow<'_>> = corpus
        .iter()
        .map(|(rid, d)| ViewRow {
            rid,
            hash: d.as_ref().map(FtsDoc::content_hash),
        })
        .collect();
    idx.reconcile(rows, &|_| false, None, |rid| {
        corpus[rid].clone().expect("doc_of only for non-null rows")
    })
    .unwrap()
}

fn expected_matches(corpus: &Corpus, plan: &Plan) -> HashSet<String> {
    let p = Prepared::new(plan);
    corpus
        .iter()
        .filter_map(|(rid, d)| {
            let d = d.as_ref()?;
            p.matches(&doc_view(d)).then(|| rid.clone())
        })
        .collect()
}

/// Every row matching `plan`, scored per row under the snapshot's stats,
/// must equal the merged index top-k (k = all) — set and scores.
fn assert_scores_agree(idx: &FtsIndex, corpus: &Corpus, plan: &Plan, ctx: &str) {
    let snap = idx.snapshot();
    let prepared = snap.prepare(plan).unwrap();
    let mut per_row: BTreeMap<String, f32> = BTreeMap::new();
    for (rid, d) in corpus {
        if let Some(d) = d
            && let Some(s) = prepared.score(&doc_view(d))
        {
            per_row.insert(rid.clone(), s);
        }
    }
    let top = snap.top_k(plan, corpus.len() + 1).unwrap();
    let index: BTreeMap<String, f32> = top.into_iter().collect();
    assert_eq!(
        per_row.keys().collect::<Vec<_>>(),
        index.keys().collect::<Vec<_>>(),
        "{ctx}: top-k set differs for {plan:?}"
    );
    for (rid, s) in &per_row {
        let t = index[rid];
        assert!(
            (s - t).abs() <= 1e-4 * s.abs().max(1.0),
            "{ctx}: score mismatch for {rid}: per-row {s} vs tantivy {t} in {plan:?}"
        );
        assert!(s.is_finite());
    }
}

fn random_corpus(rng: &mut fastrand::Rng, n: usize) -> Corpus {
    (0..n)
        .map(|i| {
            let d = if rng.u8(..15) == 0 {
                None
            } else {
                Some(random_doc(rng))
            };
            (format!("r{i:04}"), d)
        })
        .collect()
}

#[test]
fn evaluator_matches_tantivy_and_scores_agree() {
    for seed in [1u64, 7, 42, 1234] {
        let mut rng = fastrand::Rng::with_seed(seed);
        let corpus = random_corpus(&mut rng, 160);
        let idx = ram_index(1 << 20);
        reconcile_corpus(&idx, &corpus);
        idx.flush().unwrap();
        assert_eq!(idx.snapshot().delta_len(), 0, "flush empties the delta");
        for qi in 0..150 {
            let q = random_query(&mut rng, 3);
            let Some(plan) = Plan::lower_single(Some(&q)) else {
                continue;
            };
            let got = idx.candidates(&plan).unwrap();
            let want = expected_matches(&corpus, &plan);
            assert_eq!(
                got, want,
                "seed {seed} query {qi}: result set differs for {plan:?}"
            );
            assert_scores_agree(&idx, &corpus, &plan, &format!("seed {seed} query {qi}"));
        }
        idx.close().unwrap();
    }
}

#[test]
fn delta_shadows_committed_docs() {
    let mut rng = fastrand::Rng::with_seed(99);
    let mut corpus = random_corpus(&mut rng, 120);
    let idx = ram_index(1 << 20);
    reconcile_corpus(&idx, &corpus);
    idx.flush().unwrap();
    // Mutate: update, delete, null-out and insert rows, without committing.
    let keys: Vec<String> = corpus.keys().cloned().collect();
    for k in keys.iter().step_by(3) {
        corpus.insert(k.clone(), Some(random_doc(&mut rng)));
    }
    for k in keys.iter().skip(1).step_by(7) {
        corpus.remove(k);
    }
    for k in keys.iter().skip(2).step_by(11) {
        corpus.insert(k.clone(), None);
    }
    for i in 0..15 {
        corpus.insert(format!("new{i}"), Some(random_doc(&mut rng)));
    }
    let out = reconcile_corpus(&idx, &corpus);
    assert!(!out.bulk && out.changed() > 0);
    assert!(idx.snapshot().delta_len() > 0, "changes live in the delta");
    for phase in ["delta", "committed"] {
        for qi in 0..120 {
            let q = random_query(&mut rng, 3);
            let Some(plan) = Plan::lower_single(Some(&q)) else {
                continue;
            };
            assert_eq!(
                idx.candidates(&plan).unwrap(),
                expected_matches(&corpus, &plan),
                "{phase} query {qi}: {plan:?}"
            );
            assert_scores_agree(&idx, &corpus, &plan, &format!("{phase} query {qi}"));
        }
        idx.flush().unwrap();
        assert_eq!(idx.snapshot().delta_len(), 0);
    }
    let s = idx.stats();
    assert_eq!(s.known_rows, corpus.len());
    assert_eq!(s.null_rows, corpus.values().filter(|d| d.is_none()).count());
    assert_eq!(s.committed_docs as usize, corpus.len() - s.null_rows);
}

#[test]
fn background_commit_at_threshold_and_bulk_build() {
    let mut rng = fastrand::Rng::with_seed(5);
    let mut corpus = random_corpus(&mut rng, 300);
    let idx = ram_index(64);
    let out = reconcile_corpus(&idx, &corpus);
    assert!(out.bulk, "a cold index with a large view bulk-builds");
    assert_eq!(idx.snapshot().delta_len(), 0);
    let s = idx.stats();
    assert_eq!(
        s.committed_docs as usize,
        corpus.values().filter(|d| d.is_some()).count()
    );
    // 100 updates cross the 64-row threshold: a background commit runs.
    let keys: Vec<String> = corpus.keys().take(100).cloned().collect();
    for k in &keys {
        corpus.insert(k.clone(), Some(random_doc(&mut rng)));
    }
    reconcile_corpus(&idx, &corpus);
    // Results are exact whether or not the commit has landed yet.
    let plan = Plan::lower_single(Some(&FtsQuery::Leaf {
        field: None,
        leaf: Leaf::Term("alpha".into()),
    }))
    .unwrap();
    assert_eq!(
        idx.candidates(&plan).unwrap(),
        expected_matches(&corpus, &plan)
    );
    idx.flush().unwrap();
    assert_eq!(
        idx.candidates(&plan).unwrap(),
        expected_matches(&corpus, &plan)
    );
    assert_scores_agree(&idx, &corpus, &plan, "after background commit");
}

#[test]
fn empty_index_is_safe() {
    let idx = ram_index(16);
    let plan = Plan::lower_single(Some(&FtsQuery::Leaf {
        field: None,
        leaf: Leaf::Term("alpha".into()),
    }))
    .unwrap();
    assert!(idx.candidates(&plan).unwrap().is_empty());
    assert!(idx.top_k(&plan, 10).unwrap().is_empty());
    // A transaction-private row scored against N = 0 statistics: finite.
    let snap = idx.snapshot();
    let doc = FtsDoc::single(vec![lex("alpha", &[1, 3]), lex("beta", &[2])]);
    let s = snap.prepare(&plan).unwrap().score(&doc_view(&doc)).unwrap();
    assert!(s.is_finite() && s > 0.0, "{s}");
    let phrase = Plan::Phrase {
        field: 0,
        terms: vec![(0, "alpha".into()), (1, "beta".into())],
    };
    let s = snap
        .prepare(&phrase)
        .unwrap()
        .score(&doc_view(&doc))
        .unwrap();
    assert!(s.is_finite(), "{s}");
}

#[test]
fn empty_doc_matches_negation_but_null_does_not() {
    let idx = ram_index(1 << 20);
    let mut corpus: Corpus = BTreeMap::new();
    corpus.insert("empty".into(), Some(FtsDoc::single(vec![])));
    corpus.insert("null".into(), None);
    corpus.insert(
        "full".into(),
        Some(FtsDoc::single(vec![lex("alpha", &[1])])),
    );
    reconcile_corpus(&idx, &corpus);
    let not_alpha = Plan::lower_single(Some(&FtsQuery::Not(Box::new(FtsQuery::Leaf {
        field: None,
        leaf: Leaf::Term("alpha".into()),
    }))))
    .unwrap();
    let want: HashSet<String> = ["empty".to_string()].into();
    assert_eq!(idx.candidates(&not_alpha).unwrap(), want, "from the delta");
    idx.flush().unwrap();
    assert_eq!(idx.candidates(&not_alpha).unwrap(), want, "committed");
    assert_scores_agree(&idx, &corpus, &not_alpha, "negation");
}

#[test]
fn exclude_leaves_private_rows_untouched() {
    let idx = ram_index(1 << 20);
    let mut corpus: Corpus = BTreeMap::new();
    corpus.insert("a".into(), Some(FtsDoc::single(vec![lex("alpha", &[1])])));
    corpus.insert("b".into(), Some(FtsDoc::single(vec![lex("beta", &[1])])));
    reconcile_corpus(&idx, &corpus);
    // A transaction rewrote `a` and deleted `b`; neither may reach the
    // shared index.
    let mut private = corpus.clone();
    private.insert("a".into(), Some(FtsDoc::single(vec![lex("gamma", &[1])])));
    private.remove("b");
    let rows: Vec<ViewRow<'_>> = private
        .iter()
        .map(|(rid, d)| ViewRow {
            rid,
            hash: d.as_ref().map(FtsDoc::content_hash),
        })
        .collect();
    let out = idx
        .reconcile(rows, &|rid| rid == "a" || rid == "b", Some(1), |rid| {
            private[rid].clone().unwrap()
        })
        .unwrap();
    assert_eq!(out.changed(), 0);
    let alpha = Plan::Term {
        field: 0,
        word: "alpha".into(),
    };
    let beta = Plan::Term {
        field: 0,
        word: "beta".into(),
    };
    assert_eq!(idx.candidates(&alpha).unwrap(), ["a".to_string()].into());
    assert_eq!(idx.candidates(&beta).unwrap(), ["b".to_string()].into());
    // A view with private rows never records its fingerprint.
    let again = idx
        .reconcile(
            [ViewRow {
                rid: "a",
                hash: Some(0),
            }],
            &|_| true,
            Some(1),
            |_| unreachable!(),
        )
        .unwrap();
    assert!(!again.fast_path);
}

#[test]
fn hyphenated_word_query_is_a_same_position_phrase() {
    let idx = ram_index(1 << 20);
    let mut corpus: Corpus = BTreeMap::new();
    let doc = |t: &str| Some(FtsDoc::from_texts(TsConfig::English, &[t]));
    corpus.insert("1".into(), doc("a state-of-the-art solution"));
    corpus.insert("2".into(), doc("the state of the art"));
    corpus.insert("3".into(), doc("art state"));
    reconcile_corpus(&idx, &corpus);
    idx.flush().unwrap();
    let opts = ParseOptions::new(TsConfig::English);
    for (q, want) in [
        ("state-of-the-art", vec!["1"]),
        // hword parts share the compound's position, so the spaced phrase
        // (offsets 0, 3) does not match the compound.
        ("\"state of the art\"", vec!["2"]),
        ("\"art state\"", vec!["3"]),
        ("state art", vec!["1", "2", "3"]),
        ("stat*", vec!["1", "2", "3"]),
        // Fuzzy terms are not stemmed; they match indexed (stemmed) lexemes:
        // "solution" is indexed as "solut".
        ("solot~1", vec!["1"]),
        ("solot~0", vec![]),
        ("soluton~1", vec![]),
        ("art -solution", vec!["2", "3"]),
    ] {
        let parsed = parse_query(q, &opts).unwrap();
        let plan = Plan::lower_single(parsed.as_ref()).unwrap();
        let mut got: Vec<String> = idx.candidates(&plan).unwrap().into_iter().collect();
        got.sort();
        assert_eq!(got, want, "{q} → {plan:?}");
        assert_eq!(
            expected_matches(&corpus, &plan).len(),
            want.len(),
            "evaluator agrees for {q}"
        );
        assert_scores_agree(&idx, &corpus, &plan, q);
    }
}

#[test]
fn persistence_reuse_and_identity_rebuild() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("idx");
    let mut rng = fastrand::Rng::with_seed(3);
    let corpus = random_corpus(&mut rng, 50);
    let docs = corpus.values().filter(|d| d.is_some()).count() as u64;
    let rows = || -> Vec<ViewRow<'_>> {
        corpus
            .iter()
            .map(|(rid, d)| ViewRow {
                rid,
                hash: d.as_ref().map(FtsDoc::content_hash),
            })
            .collect()
    };
    let open = |spec: u64| {
        FtsIndex::open(
            FtsIndexOptions::new(vec!["lex".into()], TsConfig::English, spec).with_dir(&path),
        )
        .unwrap()
    };
    {
        let idx = open(1);
        // A second open of the same directory shares the live handle.
        let again = open(1);
        assert!(Arc::ptr_eq(&idx, &again));
        assert!(
            FtsIndex::open(
                FtsIndexOptions::new(vec!["lex".into()], TsConfig::English, 2).with_dir(&path)
            )
            .is_err()
        );
        idx.reconcile(rows(), &|_| false, Some(77), |rid| {
            corpus[rid].clone().unwrap()
        })
        .unwrap();
        idx.close().unwrap();
        assert!(idx.flush().is_err(), "closed handles refuse work");
    }
    {
        // Reopen: committed docs and the view fingerprint are reused.
        let idx = open(1);
        assert_eq!(idx.stats().committed_docs, docs);
        let out = idx
            .reconcile(rows(), &|_| false, Some(77), |_| panic!("no row changed"))
            .unwrap();
        assert!(out.fast_path, "payload fingerprint skips reconcile");
        // Without the fingerprint, the known map (from fast fields) still
        // finds nothing to do except re-learning NULL rows.
        let out = idx
            .reconcile(rows(), &|_| false, None, |_| panic!("no row changed"))
            .unwrap();
        assert_eq!(out.changed(), 0);
        idx.close().unwrap();
    }
    {
        // A different spec wipes and starts empty.
        let idx = open(2);
        assert_eq!(idx.stats().committed_docs, 0);
        idx.reconcile(rows(), &|_| false, None, |rid| corpus[rid].clone().unwrap())
            .unwrap();
        idx.close().unwrap();
    }
    {
        // A foreign analyzer version in the payload also forces a rebuild.
        let index = tantivy::Index::open_in_dir(&path).unwrap();
        let mut payload: serde_json::Value =
            serde_json::from_str(index.load_metas().unwrap().payload.as_deref().unwrap()).unwrap();
        payload["analyzer_version"] =
            serde_json::json!(crate::text::analyzer::ANALYZER_VERSION + 1);
        let mut w: tantivy::IndexWriter = index.writer(15_000_000).unwrap();
        let mut prepared = w.prepare_commit().unwrap();
        prepared.set_payload(&payload.to_string());
        prepared.commit().unwrap();
        w.wait_merging_threads().unwrap();
        let idx = open(2);
        assert_eq!(idx.stats().committed_docs, 0, "analyzer mismatch rebuilds");
        idx.close().unwrap();
    }
}

#[test]
fn writer_lru_cap_closes_cold_writers() {
    super::engine::set_max_open_writers(2);
    let idxs: Vec<_> = (0..4).map(|_| ram_index(1 << 20)).collect();
    for (i, idx) in idxs.iter().enumerate() {
        let mut corpus: Corpus = BTreeMap::new();
        corpus.insert(
            format!("{i}"),
            Some(FtsDoc::single(vec![lex("alpha", &[1])])),
        );
        reconcile_corpus(idx, &corpus);
        idx.flush().unwrap();
    }
    // Every index still has its data, including the ones whose writer was
    // closed to respect the cap, and can take more writes.
    for (i, idx) in idxs.iter().enumerate() {
        let alpha = Plan::Term {
            field: 0,
            word: "alpha".into(),
        };
        assert_eq!(idx.candidates(&alpha).unwrap(), [format!("{i}")].into());
        idx.upsert("extra", 1, Some(FtsDoc::single(vec![lex("alpha", &[1])])))
            .unwrap();
        idx.flush().unwrap();
        assert_eq!(idx.candidates(&alpha).unwrap().len(), 2);
        idx.remove("extra").unwrap();
        assert_eq!(idx.candidates(&alpha).unwrap().len(), 1);
    }
    super::engine::set_max_open_writers(DEFAULT_MAX_OPEN_WRITERS);
    for idx in idxs {
        idx.close().unwrap();
    }
}

#[test]
fn multi_field_queries_and_boosts() {
    let mut opts = FtsIndexOptions::new(vec!["title".into(), "body".into()], TsConfig::English, 1);
    opts.delta_commit_rows = 1 << 20;
    let idx = FtsIndex::open(opts).unwrap();
    let mut corpus: Corpus = BTreeMap::new();
    let d = |t: &str, b: &str| Some(FtsDoc::from_texts(TsConfig::English, &[t, b]));
    corpus.insert("1".into(), d("Rust databases", "fast storage engines"));
    corpus.insert("2".into(), d("Cooking", "rust removal from pans"));
    corpus.insert("3".into(), d("Gardening", "slow growth"));
    reconcile_corpus(&idx, &corpus);
    idx.flush().unwrap();
    let fields = vec!["title".to_string(), "body".to_string()];
    let opts = ParseOptions::new(TsConfig::English).with_fields(&fields);
    let cases = [
        ("rust", vec!["1", "2"]),
        ("title:rust", vec!["1"]),
        ("body:(rust OR slow)", vec!["2", "3"]),
        ("body:\"fast storage\"", vec!["1"]),
        ("title:rust^3 OR body:growth", vec!["1", "3"]),
    ];
    for (q, want) in cases {
        let parsed = parse_query(q, &opts).unwrap();
        let plan = Plan::lower(parsed.as_ref(), &[(0, 2.0), (1, 1.0)]).unwrap();
        let mut got: Vec<String> = idx.candidates(&plan).unwrap().into_iter().collect();
        got.sort();
        assert_eq!(got, want, "{q}");
        assert_scores_agree(&idx, &corpus, &plan, q);
    }
    // Title boost 2 ranks the title hit first.
    let plan = Plan::lower(
        parse_query("rust", &opts).unwrap().as_ref(),
        &[(0, 2.0), (1, 1.0)],
    )
    .unwrap();
    assert_eq!(idx.top_k(&plan, 1).unwrap()[0].0, "1");
    let err = parse_query("author:x", &opts).unwrap_err();
    assert_eq!(err.sqlstate(), "22023");
}

#[test]
fn parser_shapes_and_errors() {
    let opts = ParseOptions::new(TsConfig::English);
    let p = |q: &str| parse_query(q, &opts);
    let term = |w: &str| FtsQuery::Leaf {
        field: None,
        leaf: Leaf::Term(w.into()),
    };
    assert_eq!(p("Rats").unwrap(), Some(term("rat")));
    assert_eq!(p("the").unwrap(), None, "stop words analyze away");
    assert_eq!(p("   ").unwrap(), None);
    assert_eq!(
        p("cats AND dogs").unwrap(),
        Some(FtsQuery::And(vec![term("cat"), term("dog")]))
    );
    assert_eq!(p("cats dogs").unwrap(), p("cats AND dogs").unwrap());
    assert_eq!(
        p("cats OR dogs mice").unwrap(),
        Some(FtsQuery::Or(vec![
            term("cat"),
            FtsQuery::And(vec![term("dog"), term("mice")])
        ]))
    );
    assert_eq!(
        p("cats -dogs").unwrap(),
        Some(FtsQuery::And(vec![
            term("cat"),
            FtsQuery::Not(Box::new(term("dog")))
        ]))
    );
    assert_eq!(p("+cats NOT dogs").unwrap(), p("cats -dogs").unwrap());
    assert_eq!(
        p("the cats").unwrap(),
        Some(term("cat")),
        "stop word dropped from AND"
    );
    assert_eq!(
        p("\"fat rats\"").unwrap(),
        Some(FtsQuery::Leaf {
            field: None,
            leaf: Leaf::Phrase(vec![(0, "fat".into()), (1, "rat".into())])
        })
    );
    assert_eq!(
        p("\"rats of the city\"").unwrap(),
        Some(FtsQuery::Leaf {
            field: None,
            leaf: Leaf::Phrase(vec![(0, "rat".into()), (3, "citi".into())])
        }),
        "stop words keep their position gap"
    );
    assert_eq!(
        p("Runn*").unwrap(),
        Some(FtsQuery::Leaf {
            field: None,
            leaf: Leaf::Prefix("runn".into())
        }),
        "prefix is lowercased, not stemmed"
    );
    assert_eq!(
        p("Running~1").unwrap(),
        Some(FtsQuery::Leaf {
            field: None,
            leaf: Leaf::Fuzzy("running".into(), 1)
        })
    );
    assert_eq!(
        p("cat~").unwrap(),
        Some(FtsQuery::Leaf {
            field: None,
            leaf: Leaf::Fuzzy("cat".into(), 2)
        })
    );
    assert_eq!(
        p("(cats OR dogs)^2").unwrap(),
        Some(FtsQuery::Boost(
            Box::new(FtsQuery::Or(vec![term("cat"), term("dog")])),
            2.0
        ))
    );
    // Without field syntax `a:b` is an ordinary word the analyzer splits.
    assert_eq!(
        p("title:cat").unwrap(),
        Some(FtsQuery::Leaf {
            field: None,
            leaf: Leaf::Phrase(vec![(0, "titl".into()), (1, "cat".into())])
        })
    );

    for (q, state) in [
        ("\"fat rats\"~2", "0A000"),
        ("cat~3", "22023"),
        ("\"unterminated", "42601"),
        ("(cats", "42601"),
        ("cats)", "42601"),
        ("cats^", "42601"),
        ("^2", "42601"),
        ("fo*o", "42601"),
        ("*", "42601"),
        ("cats -", "42601"),
        ("AND", "42601"),
    ] {
        let err = p(q).unwrap_err();
        assert_eq!(err.sqlstate(), state, "{q}: {err}");
    }
    // Pure negation lowers to All minus the operand.
    let plan = Plan::lower_single(p("-cats").unwrap().as_ref()).unwrap();
    assert_eq!(
        plan,
        Plan::Bool {
            must: vec![Plan::All],
            should: vec![],
            must_not: vec![Plan::Term {
                field: 0,
                word: "cat".into()
            }],
        }
    );
}

#[test]
fn tokenizer_offsets_cover_source_text() {
    use tantivy::tokenizer::{TokenStream, Tokenizer};
    let text = "The Fat-Rats ate user@example.com";
    let mut t = tokenizer::AnalyzerTokenizer::new(TsConfig::English);
    let mut stream = t.token_stream(text);
    let mut seen = Vec::new();
    while let Some(tok) = stream.next() {
        assert!(tok.offset_from < tok.offset_to && tok.offset_to <= text.len());
        seen.push((
            tok.text.clone(),
            tok.position,
            &text[tok.offset_from..tok.offset_to],
        ));
    }
    assert!(seen.contains(&("rat".into(), 2, "Rats")), "{seen:?}");
    assert!(
        seen.contains(&("fat-rats".into(), 2, "Fat-Rats")),
        "{seen:?}"
    );
    assert!(
        seen.contains(&("user@example.com".into(), 4, "user@example.com")),
        "{seen:?}"
    );
}

#[cfg(feature = "sql")]
#[test]
fn tsquery_lowering_matches_relational_eval() {
    use crate::relational::fts::{eval_match, parse_tsquery, parse_tsvector};
    let tsv = parse_tsvector("'alpha':1 'beta':2 'gamma':5").unwrap();
    let lexemes: Vec<Lexeme> = tsv.iter().map(Lexeme::from).collect();
    for q in [
        "alpha & beta",
        "alpha & !beta",
        "!zeta",
        "zeta | gamma",
        "!(alpha | zeta)",
    ] {
        let node = parse_tsquery(q).unwrap().unwrap();
        let plan = Plan::lower_single(Some(&query::from_tsquery(&node))).unwrap();
        let p = Prepared::new(&plan);
        assert_eq!(p.matches(&[tsv.as_slice()]), eval_match(&tsv, &node), "{q}");
        assert_eq!(
            p.matches(&[lexemes.as_slice()]),
            eval_match(&tsv, &node),
            "{q}"
        );
    }
}
