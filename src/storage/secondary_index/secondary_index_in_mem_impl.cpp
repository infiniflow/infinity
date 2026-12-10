// Copyright(C) 2023 InfiniFlow, Inc. All rights reserved.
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

module;

#include <atomic>
#include <cassert>

module infinity_core:secondary_index_in_mem.impl;

import :secondary_index_in_mem;
import :default_values;
import :buffer_manager;
import :block_column_iter;
import :infinity_exception;
import :secondary_index_data;
import :buffer_handle;
import :logger;
import :base_memindex;
import :memindex_tracer;
import :column_vector;
import :buffer_obj;
import :rcu_multimap;
import :json_flattener;
import :value;

import std;

import logical_type;
import internal_types;
import column_def;
import json_term;

namespace infinity {

constexpr u32 map_memory_bloat_factor = 3;

// No wrapper needed anymore - RcuMultiMap now works with POD types directly

template <typename RawValueType, typename CardinalityTag>
class SecondaryIndexInMemT final : public SecondaryIndexInMem {
    using KeyType = ConvertToOrderedType<RawValueType>;
    const RowID begin_row_id_;
    // Replaced std::multimap + mutex with RcuMultiMap for better concurrent performance
    RcuMultiMap<KeyType, u32> in_mem_secondary_index_;
    std::atomic<size_t> json_key_bytes_{0};

    // Physical input slots, including NULLs. The file worker separately needs GetRowCount() to size the payload.
    std::atomic<u32> row_count_{0};

protected:
    // Memory cost per row for non-JSON indexes (1 row = 1 entry).
    // JSON indexes track exact memory via json_key_bytes_, not this.
    u32 MemoryCostOfEachRow() const override { return map_memory_bloat_factor * (sizeof(KeyType) + sizeof(u32)); }

    u32 MemoryCostOfThis() const override { return sizeof(*this); }

    size_t GetMemUsed() const override {
        if constexpr (std::is_same_v<RawValueType, JsonTermT>) {
            return json_key_bytes_.load(std::memory_order_relaxed) + GetEntryCount() * sizeof(u32);
        } else {
            return GetRowCount() * MemoryCostOfEachRow();
        }
    }

public:
    explicit SecondaryIndexInMemT(const RowID begin_row_id, SecondaryIndexCardinality cardinality)
        : SecondaryIndexInMem(cardinality), begin_row_id_(begin_row_id) {
        IncreaseMemoryUsageBase(MemoryCostOfThis());
    }
    ~SecondaryIndexInMemT() override { DecreaseMemoryUsageBase(MemoryCostOfThis() + GetMemUsed()); }
    virtual RowID GetBeginRowID() const override { return begin_row_id_; }

    u32 GetRowCount() const override {
        // Returns the number of data rows inserted into this index.
        if constexpr (std::is_same_v<RawValueType, JsonTermT>) {
            // For JSON: one data row → many entries, need to track separately.
            return row_count_;
        } else {
            // For non-JSON: one entry per row, no separate counter needed.
            return static_cast<u32>(in_mem_secondary_index_.size());
        }
    }

    const ChunkIndexMetaInfo GetChunkIndexMetaInfo() const override {
        const auto keys = GetRowCount();
        const auto slots = row_count_.load(std::memory_order_relaxed);
        // row_cnt sizes the existing secondary payload. Its otherwise unused
        // term count carries physical coverage only when it differs.
        return ChunkIndexMetaInfo{"", begin_row_id_, keys, slots == keys ? 0u : slots, 0};
    }

    u32 GetEntryCount() const override {
        // Returns the number of index entries in the multimap.
        // RcuMultiMap is thread-safe, no lock needed
        // For JSON: one data row → many entries (entry count ≥ row count).
        return static_cast<u32>(in_mem_secondary_index_.size());
    }

    void InsertBlockData(SegmentOffset block_offset, const ColumnVector &col, BlockOffset offset, BlockOffset row_count) override {
        if constexpr (std::is_same_v<RawValueType, JsonTermT>) {
            // For JSON, we need to flatten each JSON document and insert multiple terms per row
            return InsertBlockDataJson(block_offset, col, offset, row_count);
        }
        MemIndexInserterIter1<RawValueType> iter(block_offset, col, offset, row_count);
        const auto inserted_rows = InsertInner(iter);
        assert(inserted_rows <= row_count);
        row_count_.fetch_add(row_count, std::memory_order_relaxed);
        IncreaseMemoryUsageBase(inserted_rows * MemoryCostOfEachRow());
    }

    // Special insertion for JSON: flatten each JSON document and insert multiple terms per row
    void InsertBlockDataJson(SegmentOffset block_offset, const ColumnVector &col, BlockOffset offset, BlockOffset row_count) {
        u32 inserted_count = 0;
        size_t key_bytes = 0;
        for (BlockOffset i = 0; i < row_count; ++i) {
            // Get the JSON value at position offset + i
            Value value = col.GetValueByIndex(offset + i);
            const auto &extra_info = value.value_info_;
            if (extra_info && extra_info->type_ == ExtraValueInfoType::JSON_VALUE_INFO) {
                auto *json_info = static_cast<JsonValueInfo *>(extra_info.get());
                auto terms = JsonFlattener::FlattenDocument(json_info->bson_elements_.data(), json_info->bson_elements_.size());
                for (const auto &term : terms) {
                    JsonTermT key(term.term_);
                    key_bytes += sizeof(JsonTermT) + key.ToString().size();
                    in_mem_secondary_index_.Insert(key, block_offset + offset + i);
                    ++inserted_count;
                }
            }
        }
        json_key_bytes_.fetch_add(key_bytes, std::memory_order_relaxed);
        IncreaseMemoryUsageBase(key_bytes + static_cast<size_t>(inserted_count) * sizeof(u32));
        row_count_.fetch_add(row_count, std::memory_order_relaxed);
    }

    void Dump(BufferObj *buffer_obj) const override {
        BufferHandle handle = buffer_obj->Load();

        // Use template specialization based on CardinalityTag
        if constexpr (std::is_same_v<CardinalityTag, HighCardinalityTag>) {
            auto data_ptr = static_cast<SecondaryIndexDataBase<HighCardinalityTag> *>(handle.GetDataMut());
            std::multimap<KeyType, u32> temp_map;
            const_cast<RcuMultiMap<KeyType, u32> &>(in_mem_secondary_index_).GetMergedMultiMap(temp_map);
            data_ptr->InsertData(&temp_map);
        } else if constexpr (std::is_same_v<CardinalityTag, LowCardinalityTag>) {
            auto data_ptr = static_cast<SecondaryIndexDataBase<LowCardinalityTag> *>(handle.GetDataMut());

            // For BooleanT, SecondaryIndexDataLowCardinalityT<bool> expects std::multimap<bool, u32>
            // even though it stores uint8_t internally
            if constexpr (std::is_same_v<RawValueType, BooleanT>) {
                std::multimap<bool, u32> bool_map;
                const_cast<RcuMultiMap<bool, u32> &>(in_mem_secondary_index_).GetMergedMultiMap(bool_map);
                data_ptr->InsertData(&bool_map);
            } else {
                std::multimap<KeyType, u32> temp_map;
                const_cast<RcuMultiMap<KeyType, u32> &>(in_mem_secondary_index_).GetMergedMultiMap(temp_map);
                data_ptr->InsertData(&temp_map);
            }
        } else {
            UnrecoverableError("Unsupported cardinality tag type");
        }
    }
    std::pair<u32, Bitmask> RangeQuery(const void *input) const override {
        const auto &[segment_row_count, b, e] = *static_cast<const std::tuple<u32, KeyType, KeyType> *>(input);
        return RangeQueryInner(segment_row_count, b, e);
    }

private:
    u32 InsertInner(auto &iter) {
        u32 inserted_count = 0;
        u32 bitmap_idx = 0;
        // No lock needed - RcuMultiMap handles concurrency internally
        while (true) {
            auto opt = iter.Next();
            if (!opt.has_value()) {
                break;
            }
            auto &nulls_ptr = iter.column_vector()->nulls_ptr_;
            if (nulls_ptr && !nulls_ptr->IsTrue(bitmap_idx++)) {
                continue;
            }
            const auto &[v_ptr, offset] = opt.value();
            if constexpr (std::is_same_v<RawValueType, VarcharT>) {
                auto column_vector = iter.column_vector();
                std::span<const char> data = column_vector->GetVarcharInner(*v_ptr);
                const KeyType key = ConvertToOrderedKeyValue(std::string_view{data.data(), data.size()});
                // Insert u32 offset directly
                in_mem_secondary_index_.Insert(key, offset);
            } else if constexpr (std::is_same_v<RawValueType, BooleanT>) {
                // Boolean values are stored as compact bits in ColumnVector, not as regular bytes
                // We need to read them using GetCompactBit instead of direct pointer access
                auto column_vector = iter.column_vector();
                // The offset in the iterator is the actual segment offset
                // We need to get the boolean value using the correct method
                const bool bool_value = column_vector->buffer_->GetCompactBit(offset);
                const KeyType key = ConvertToOrderedKeyValue(bool_value);
                // Insert u32 offset directly
                in_mem_secondary_index_.Insert(key, offset);
            } else if constexpr (std::is_same_v<RawValueType, JsonTermT>) {
                // JsonTermT is handled specially: it is already a string term
                // No need to convert, just use it directly
                const auto &json_term = *v_ptr;
                in_mem_secondary_index_.Insert(json_term, offset);
            } else {
                const KeyType key = ConvertToOrderedKeyValue(*v_ptr);
                // Insert u32 offset directly
                in_mem_secondary_index_.Insert(key, offset);
            }
            ++inserted_count;
        }
        return inserted_count;
    }

    std::pair<u32, Bitmask> RangeQueryInner(const u32 segment_row_count, const KeyType b, const KeyType e) const {
        std::vector<u32> result;
        const u32 result_size = in_mem_secondary_index_.range(b, e, result);
        std::pair<u32, Bitmask> result_var(result_size, Bitmask(segment_row_count));
        result_var.second.SetAllFalse();

        for (const u32 offset : result) {
            // Bounds check: offset may exceed segment_row_count if mem index contains
            // uncommitted entries from concurrent INSERT. These should not be visible to
            // this transaction, so we skip them.
            if (offset < segment_row_count) {
                result_var.second.SetTrue(offset);
            }
        }

        result_var.second.RunOptimize();
        return result_var;
    }
};

MemIndexTracerInfo SecondaryIndexInMem::GetInfo() const {
    const auto row_cnt = GetRowCount();
    const auto mem = MemoryCostOfThis() + GetMemUsed();
    return MemIndexTracerInfo(nullptr, nullptr, nullptr, mem, row_cnt);
}

const ChunkIndexMetaInfo SecondaryIndexInMem::GetChunkIndexMetaInfo() const { return ChunkIndexMetaInfo{"", GetBeginRowID(), GetRowCount(), 0, 0}; }

std::shared_ptr<SecondaryIndexInMem>
SecondaryIndexInMem::NewSecondaryIndexInMem(const DataType &index_data_type, RowID begin_row_id, SecondaryIndexCardinality cardinality) {
    // Select template specialization based on cardinality
    if (cardinality == SecondaryIndexCardinality::kHighCardinality) {
        switch (index_data_type.type()) {
            case LogicalType::kBoolean: {
                // Boolean is inherently low cardinality (only 2 values), use LowCardinalityTag
                return std::make_shared<SecondaryIndexInMemT<BooleanT, LowCardinalityTag>>(begin_row_id, cardinality);
            }
            case LogicalType::kTinyInt: {
                return std::make_shared<SecondaryIndexInMemT<TinyIntT, HighCardinalityTag>>(begin_row_id, cardinality);
            }
            case LogicalType::kSmallInt: {
                return std::make_shared<SecondaryIndexInMemT<SmallIntT, HighCardinalityTag>>(begin_row_id, cardinality);
            }
            case LogicalType::kInteger: {
                return std::make_shared<SecondaryIndexInMemT<IntegerT, HighCardinalityTag>>(begin_row_id, cardinality);
            }
            case LogicalType::kBigInt: {
                return std::make_shared<SecondaryIndexInMemT<BigIntT, HighCardinalityTag>>(begin_row_id, cardinality);
            }
            case LogicalType::kFloat: {
                return std::make_shared<SecondaryIndexInMemT<FloatT, HighCardinalityTag>>(begin_row_id, cardinality);
            }
            case LogicalType::kDouble: {
                return std::make_shared<SecondaryIndexInMemT<DoubleT, HighCardinalityTag>>(begin_row_id, cardinality);
            }
            case LogicalType::kDate: {
                return std::make_shared<SecondaryIndexInMemT<DateT, HighCardinalityTag>>(begin_row_id, cardinality);
            }
            case LogicalType::kTime: {
                return std::make_shared<SecondaryIndexInMemT<TimeT, HighCardinalityTag>>(begin_row_id, cardinality);
            }
            case LogicalType::kDateTime: {
                return std::make_shared<SecondaryIndexInMemT<DateTimeT, HighCardinalityTag>>(begin_row_id, cardinality);
            }
            case LogicalType::kTimestamp: {
                return std::make_shared<SecondaryIndexInMemT<TimestampT, HighCardinalityTag>>(begin_row_id, cardinality);
            }
            case LogicalType::kVarchar: {
                return std::make_shared<SecondaryIndexInMemT<VarcharT, HighCardinalityTag>>(begin_row_id, cardinality);
            }
            case LogicalType::kJson: {
                UnrecoverableError("JSON secondary index only supports low cardinality");
                return nullptr;
            }
            default: {
                return nullptr;
            }
        }
    } else if (cardinality == SecondaryIndexCardinality::kLowCardinality) {
        switch (index_data_type.type()) {
            case LogicalType::kBoolean: {
                return std::make_shared<SecondaryIndexInMemT<BooleanT, LowCardinalityTag>>(begin_row_id, cardinality);
            }
            case LogicalType::kTinyInt: {
                return std::make_shared<SecondaryIndexInMemT<TinyIntT, LowCardinalityTag>>(begin_row_id, cardinality);
            }
            case LogicalType::kSmallInt: {
                return std::make_shared<SecondaryIndexInMemT<SmallIntT, LowCardinalityTag>>(begin_row_id, cardinality);
            }
            case LogicalType::kInteger: {
                return std::make_shared<SecondaryIndexInMemT<IntegerT, LowCardinalityTag>>(begin_row_id, cardinality);
            }
            case LogicalType::kBigInt: {
                return std::make_shared<SecondaryIndexInMemT<BigIntT, LowCardinalityTag>>(begin_row_id, cardinality);
            }
            case LogicalType::kFloat: {
                return std::make_shared<SecondaryIndexInMemT<FloatT, LowCardinalityTag>>(begin_row_id, cardinality);
            }
            case LogicalType::kDouble: {
                return std::make_shared<SecondaryIndexInMemT<DoubleT, LowCardinalityTag>>(begin_row_id, cardinality);
            }
            case LogicalType::kDate: {
                return std::make_shared<SecondaryIndexInMemT<DateT, LowCardinalityTag>>(begin_row_id, cardinality);
            }
            case LogicalType::kTime: {
                return std::make_shared<SecondaryIndexInMemT<TimeT, LowCardinalityTag>>(begin_row_id, cardinality);
            }
            case LogicalType::kDateTime: {
                return std::make_shared<SecondaryIndexInMemT<DateTimeT, LowCardinalityTag>>(begin_row_id, cardinality);
            }
            case LogicalType::kTimestamp: {
                return std::make_shared<SecondaryIndexInMemT<TimestampT, LowCardinalityTag>>(begin_row_id, cardinality);
            }
            case LogicalType::kVarchar: {
                return std::make_shared<SecondaryIndexInMemT<VarcharT, LowCardinalityTag>>(begin_row_id, cardinality);
            }
            case LogicalType::kJson: {
                return std::make_shared<SecondaryIndexInMemT<JsonTermT, LowCardinalityTag>>(begin_row_id, cardinality);
            }
            default: {
                return nullptr;
            }
        }
    } else {
        UnrecoverableError("Invalid secondary index cardinality");
        return nullptr;
    }
}

} // namespace infinity
