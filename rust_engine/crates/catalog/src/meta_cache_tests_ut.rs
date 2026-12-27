use super::*;

#[test]
fn lookup_is_strictly_before_the_begin_timestamp() {
    let mut cache = MetaCache::new(2);
    cache.put_or_erase(CacheItemArg::Db(Arc::new(MetaDbCache::new(
        "db1", 0, 4, "k4", false,
    ))));
    assert!(cache.get_db("db1", 4).is_none());
    assert_eq!(cache.get_db("db1", 5).unwrap().commit_ts(), 4);
    assert_eq!(cache.status(MetaCacheType::Db).requests, 2);
    assert_eq!(cache.misses(MetaCacheType::Db), 1);
}
