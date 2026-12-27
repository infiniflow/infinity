use super::{put_u64, HnswEncoding, HnswIndex, Metric};
use std::io::Write;
use std::path::Path;

const MAGIC: &[u8; 8] = b"RINFHNSW";

fn put_bytes(out: &mut Vec<u8>, bytes: &[u8]) {
    put_u64(out, bytes.len() as u64);
    out.extend_from_slice(bytes);
}

/// Writes `index` to `path` atomically through a sibling temp file.
pub(crate) fn save(index: &HnswIndex, path: &Path) {
    let mut out = Vec::new();
    out.extend_from_slice(MAGIC);
    put_u64(&mut out, index.dims() as u64);
    put_u64(&mut out, index.m() as u64);
    put_u64(
        &mut out,
        match index.metric() {
            Metric::L2 => 0,
            Metric::Ip => 1,
            Metric::Cos => 2,
        },
    );
    put_u64(
        &mut out,
        match index.encoding() {
            HnswEncoding::Plain => 0,
            HnswEncoding::Lvq => 1,
            HnswEncoding::Rabitq => 2,
        },
    );
    let n = index.len();
    put_u64(&mut out, n as u64);
    put_u64(
        &mut out,
        index.entry_point().map_or(u64::MAX, |entry| entry as u64),
    );
    put_u64(&mut out, index.max_level() as u64);
    put_bytes(&mut out, &index.store_meta_bytes());
    put_bytes(&mut out, &index.store_records_bytes());
    for node in 0..n {
        put_u64(&mut out, index.level_of(node) as u64);
    }
    for layer in 0..=index.max_level() {
        for node in 0..n {
            let neighbors = index.neighbors(layer, node);
            put_u64(&mut out, neighbors.len() as u64);
            for neighbor in &neighbors {
                put_u64(&mut out, *neighbor as u64);
            }
        }
    }
    let temp = path.with_extension("tmp");
    {
        let mut file = std::fs::File::create(&temp).expect("create HNSW file");
        file.write_all(&out).expect("write HNSW file");
    }
    std::fs::rename(&temp, path).expect("rename HNSW file");
}

struct Reader {
    bytes: Vec<u8>,
    pos: usize,
}

impl Reader {
    fn take(&mut self, n: usize) -> &[u8] {
        let end = self.pos + n;
        let slice = self.bytes.get(self.pos..end).expect("truncated HNSW file");
        self.pos = end;
        slice
    }

    fn u64(&mut self) -> u64 {
        u64::from_le_bytes(self.take(8).try_into().unwrap())
    }

    fn bytes(&mut self) -> Vec<u8> {
        let len = self.u64() as usize;
        self.take(len).to_vec()
    }
}

/// Reads the parts written by [`save`] and rebuilds the index.
pub(crate) fn load(path: &Path, ef_search: usize) -> HnswIndex {
    let mut reader = Reader {
        bytes: std::fs::read(path).expect("read HNSW file"),
        pos: 0,
    };
    assert_eq!(reader.take(MAGIC.len()), MAGIC, "bad HNSW magic");
    let dims = reader.u64() as usize;
    let m = reader.u64() as usize;
    let metric = match reader.u64() {
        0 => Metric::L2,
        1 => Metric::Ip,
        _ => Metric::Cos,
    };
    let encoding = match reader.u64() {
        0 => HnswEncoding::Plain,
        1 => HnswEncoding::Lvq,
        _ => HnswEncoding::Rabitq,
    };
    let n = reader.u64() as usize;
    let entry = match reader.u64() {
        u64::MAX => None,
        entry => Some(entry as usize),
    };
    let max_level = reader.u64() as usize;
    let meta = reader.bytes();
    let records = reader.bytes();
    let levels: Vec<usize> = (0..n).map(|_| reader.u64() as usize).collect();
    let mut links = vec![vec![Vec::new(); n]; max_level + 1];
    for layer in links.iter_mut() {
        for node in layer.iter_mut() {
            let degree = reader.u64() as usize;
            *node = (0..degree).map(|_| reader.u64() as usize).collect();
        }
    }
    assert_eq!(reader.pos, reader.bytes.len(), "trailing HNSW bytes");
    // The test reconstructions start from nested lists, which is the
    // builder's shape; only a real load has a graph region to map.
    // Decoded per encoding: the file stores each store's own record layout,
    // so a plain `f32` decode is only right for `Plain`.
    let store = match encoding {
        HnswEncoding::Plain => super::Store::Plain {
            metric,
            data: super::PlainVecs::from_rows(
                dims,
                (0..n)
                    .map(|i| {
                        records[i * dims * 4..(i + 1) * dims * 4]
                            .as_chunks::<4>()
                            .0
                            .iter()
                            .map(|c| f32::from_le_bytes(*c))
                            .collect()
                    })
                    .collect(),
            ),
        },
        HnswEncoding::Lvq => super::Store::Lvq(
            crate::lvq::LvqStore::from_parts(
                match metric {
                    Metric::L2 => crate::lvq::Metric::L2,
                    Metric::Ip => crate::lvq::Metric::Ip,
                    Metric::Cos => crate::lvq::Metric::Cos,
                },
                metric == Metric::Cos,
                &meta,
                &records,
                None,
                n,
            )
            .expect("lvq store"),
        ),
        HnswEncoding::Rabitq => super::Store::Rabitq(
            crate::rabitq::RabitqStore::from_parts(
                match metric {
                    Metric::L2 => crate::rabitq::Metric::L2,
                    Metric::Ip => crate::rabitq::Metric::Ip,
                    Metric::Cos => crate::rabitq::Metric::Cos,
                },
                &meta,
                &records,
                n,
            )
            .expect("rabitq store"),
        ),
    };
    HnswIndex::from_store_parts(
        dims, m, ef_search, store, None, levels, links, entry, max_level,
    )
}
