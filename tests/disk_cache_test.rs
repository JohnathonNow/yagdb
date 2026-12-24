use std::collections::HashMap;
use yagdb::graph::{DiskStorage, ItemStorage};

#[test]
fn disk_cache_reads_through_evicts_lru_and_preserves_snapshots() {
    let path = std::env::temp_dir().join(format!("yagdb-disk-{}.bin", uuid::Uuid::new_v4()));
    let file = std::fs::OpenOptions::new()
        .create_new(true)
        .read(true)
        .write(true)
        .open(&path)
        .unwrap();
    let mut disk = DiskStorage {
        file: parking_lot::RwLock::new(file),
        cache: parking_lot::RwLock::new(HashMap::new()),
        access_tracker: parking_lot::RwLock::new(lru::LruCache::unbounded()),
        offsets: parking_lot::RwLock::new(Vec::new()),
        capacity: 2,
    };
    for value in [10u64, 20, 30] {
        disk.push(value);
    }
    assert_eq!(disk.cache.read().len(), 2);
    assert!(!disk.cache.read().contains_key(&0));
    assert_eq!(disk.get(1), Some(20));
    assert_eq!(disk.get(0), Some(10));
    assert!(disk.cache.read().contains_key(&0));
    assert!(disk.cache.read().contains_key(&1));
    assert!(!disk.cache.read().contains_key(&2));
    disk.update(0, 11);
    assert_eq!(disk.get(0), Some(11));
    let storage = ItemStorage::Disk(parking_lot::RwLock::new(disk));
    let bytes = bincode::serialize(&storage).unwrap();
    assert_eq!(bytes, bincode::serialize(&vec![11u64, 20, 30]).unwrap());
    let restored: ItemStorage<u64> = bincode::deserialize(&bytes).unwrap();
    assert_eq!(restored.get_item(0), Some(11));
    assert_eq!(restored.get_item(2), Some(30));
    drop(storage);
    std::fs::remove_file(path).unwrap();
}
