// Copyright(C) 2026 InfiniFlow, Inc. All rights reserved.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Typed WAL command payloads that replace the port's `KvBatch` for DDL:
//! `WalCmdCreateTableV2` and `WalCmdCreateIndexV2`
//! (`src/storage/wal/wal_entry_impl.cpp:1213-1234`).
//!
//! Only the two create commands are ported here; the payload builders reuse
//! the `TableDef`/`IndexDef` serialization from `ddl_def` / `index_def`.

use ::common::{Error, Result};

use super::ddl_def::{put_i32, put_str, put_u8, Reader, TableDef};
use super::index_def::IndexDef;

/// `WalCommandType::CREATE_TABLE_V2` (10).
pub const CREATE_TABLE_V2: u8 = 10;
/// `WalCommandType::CREATE_INDEX_V2` (13).
pub const CREATE_INDEX_V2: u8 = 13;

/// C++ `WalCmdCreateTableV2` (`wal_entry.cppm:287`).
#[derive(Clone, Debug, PartialEq)]
pub struct WalCmdCreateTableV2 {
    pub db_name: String,
    pub db_id: String,
    pub table_id: String,
    pub table_def: TableDef,
}

impl WalCmdCreateTableV2 {
    pub fn write_adv(&self, out: &mut Vec<u8>) {
        put_u8(out, CREATE_TABLE_V2);
        put_str(out, &self.db_name);
        put_str(out, &self.db_id);
        put_str(out, &self.table_id);
        self.table_def.write_adv(out);
    }

    /// C++ `WalCmdCreateTableV2::ReadAdv`. The replay path builds the command
    /// from `crate::wal`'s parser, so only `wal_cmd`'s round-trip test calls this
    /// decoder.
    #[allow(dead_code)]
    pub(crate) fn read_adv(r: &mut Reader<'_>) -> Result<Self> {
        if r.u8()? != CREATE_TABLE_V2 {
            return Err(Error::Storage("not a CreateTableV2 command".into()));
        }
        Ok(Self {
            db_name: r.string()?,
            db_id: r.string()?,
            table_id: r.string()?,
            table_def: TableDef::read_adv(r)?,
        })
    }
}

/// C++ `WalCmdCreateIndexV2` (`wal_entry.cppm:337`).
#[derive(Clone, Debug, PartialEq)]
pub struct WalCmdCreateIndexV2 {
    pub db_name: String,
    pub db_id: String,
    pub table_name: String,
    pub table_id: String,
    pub index_id: String,
    pub index_base: IndexDef,
    /// `segment_index_infos_`; only the empty case is needed for `CREATE INDEX`
    /// on a table with no sealed segment yet.
    pub segment_index_infos: Vec<u8>,
    pub table_key: String,
}

impl WalCmdCreateIndexV2 {
    pub fn write_adv(&self, out: &mut Vec<u8>) {
        put_u8(out, CREATE_INDEX_V2);
        put_str(out, &self.db_name);
        put_str(out, &self.db_id);
        put_str(out, &self.table_name);
        put_str(out, &self.table_id);
        put_str(out, &self.index_id);
        self.index_base.write_adv(out);
        put_i32(out, self.segment_index_infos.len() as i32);
        for b in &self.segment_index_infos {
            put_u8(out, *b);
        }
        put_str(out, &self.table_key);
    }
}

#[cfg(test)]
#[path = "wal_cmd_tests_ut.rs"]
mod tests;
