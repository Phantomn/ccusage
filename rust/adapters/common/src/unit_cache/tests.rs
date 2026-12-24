use std::fs;

use ccusage_test_support::{Environment, Fixture};

use super::{FileVersion, SWEEP_UNITS, UnitCache, create, seal};

fn with_cache_dir<T>(fixture: &Fixture, run: impl FnOnce() -> T) -> T {
    Environment::with_vars([
        ("CCUSAGE_USAGE_CACHE", Some("1".into())),
        ("XDG_CACHE_HOME", Some(fixture.path("cache").into())),
    ])
    .run(run)
}

fn store(cache: &UnitCache, path: &std::path::Path) {
    let version = FileVersion::of(path).unwrap();
    cache.put_file(
        path,
        seal(1, path, version, version.len(), b"body").unwrap(),
    );
}

#[test]
fn another_release_starts_with_an_empty_store() {
    let fixture = Fixture::new();
    with_cache_dir(&fixture, || {
        let path = fixture.write_file("log.jsonl", "{}\n");
        store(&UnitCache::open("test").unwrap(), &path);
        assert!(UnitCache::open("test").unwrap().get_file(&path).is_some());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let database = fixture.path("cache/ccusage/test-usage.db");
            let mode = fs::metadata(database).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }

        drop(create(&fixture.path("cache/ccusage/test-usage.db"), "another").unwrap());
        assert!(UnitCache::open("test").unwrap().get_file(&path).is_none());
    });
}

#[test]
fn units_of_deleted_files_are_swept_over_the_next_writes() {
    let fixture = Fixture::new();
    with_cache_dir(&fixture, || {
        let count = usize::try_from(SWEEP_UNITS).unwrap() * 2 + 10;
        let paths = (0..count)
            .map(|index| fixture.write_file(format!("logs/{index}.jsonl"), "{}\n"))
            .collect::<Vec<_>>();
        let cache = UnitCache::open("test").unwrap();
        paths.iter().for_each(|path| store(&cache, path));
        drop(cache);
        let (deleted, kept) = paths.split_at(count / 2);
        deleted
            .iter()
            .for_each(|path| fs::remove_file(path).unwrap());

        for _ in 0..4 {
            store(&UnitCache::open("test").unwrap(), &kept[0]);
        }
        let cache = UnitCache::open("test").unwrap();
        assert!(deleted.iter().all(|path| cache.get_file(path).is_none()));
        assert!(kept.iter().all(|path| cache.get_file(path).is_some()));
    });
}
