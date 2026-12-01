#!/bin/bash
# Dense-vector similarity search over the HTTP API.
#
# Creates a table with a 4-dimensional float vector, inserts four rows, builds
# an HNSW index and runs a KNN query. Run a server first:
#
#   ./build/src/infinity      # or rust_engine/target/release/infinity serve <dir>
#   bash example/http/vector_search.sh

BASE_URL="http://127.0.0.1:23820"
DATABASE_NAME="example_db"
TABLE_NAME="my_table"

# The example works in a database of its own: the DELETE below targets a table
# named `my_table`, and running that against `default_db` would delete a user's
# table that happens to share the name.
echo -e '-- Create example_db if it does not exist'
curl --request POST \
     --url http://localhost:23820/databases/example_db \
     --header 'accept: application/json' \
     --header 'content-type: application/json' \
     --data '{"create_option": "ignore_if_exists"}'
echo ""

# Drop table 'my_table' if it exists
echo -e '-- Drop table my_table if exists'
curl --request DELETE \
     --url "${BASE_URL}/databases/${DATABASE_NAME}/tables/${TABLE_NAME}" \
     --header 'accept: application/json' \
     --header 'content-type: application/json' \
     --data '{"drop_option": "ignore_if_not_exists"}'
echo ""

# Create table 'my_table'
echo -e '\n-- Create table my_table'
curl --request POST \
     --url "${BASE_URL}/databases/${DATABASE_NAME}/tables/${TABLE_NAME}" \
     --header 'accept: application/json' \
     --header 'content-type: application/json' \
     --data '{
         "create_option": "ignore_if_exists",
         "fields": [
             {"name": "num", "type": "integer"},
             {"name": "body", "type": "varchar"},
             {"name": "vec", "type": "vector,4,float"}
         ]
     }'
echo ""

# Insert 4 rows into 'my_table'
echo -e '\n-- Insert 4 rows into my_table'
curl --request POST \
     --url "${BASE_URL}/databases/${DATABASE_NAME}/tables/${TABLE_NAME}/docs" \
     --header 'accept: application/json' \
     --header 'content-type: application/json' \
     --data '[
         {"num": 1, "body": "unnecessary and harmful", "vec": [1.0, 1.2, 0.8, 0.9]},
         {"num": 2, "body": "Office for Harmful Blooms", "vec": [4.0, 4.2, 4.3, 4.5]},
         {"num": 3, "body": "A Bloom filter is a space-efficient probabilistic data structure", "vec": [4.0, 4.2, 4.3, 4.5]},
         {"num": 4, "body": "The American Football Conference", "vec": [2.0, 2.2, 2.3, 2.5]}
     ]'
echo ""

# Create an HNSW index on 'vec'
echo -e '\n-- Create HNSW index on vec'
curl --request POST \
     --url "${BASE_URL}/databases/${DATABASE_NAME}/tables/${TABLE_NAME}/indexes/my_index" \
     --header 'accept: application/json' \
     --header 'content-type: application/json' \
     --data '{
         "create_option": "error",
         "fields": ["vec"],
         "index": {
             "type": "Hnsw",
             "M": "16",
             "ef_construction": "200",
             "metric": "l2"
         }
     }'
echo ""

# KNN search: find the three rows closest to [4.0, 4.2, 4.3, 4.5]
echo -e '\n-- KNN search for [4.0, 4.2, 4.3, 4.5]'
curl --request GET \
     --url "${BASE_URL}/databases/${DATABASE_NAME}/tables/${TABLE_NAME}/docs" \
     --header 'accept: application/json' \
     --header 'content-type: application/json' \
     --data '{
         "output": ["num", "body", "_distance"],
         "search": [
             {
                 "match_method": "dense",
                 "fields": "vec",
                 "query_vector": [4.0, 4.2, 4.3, 4.5],
                 "element_type": "float",
                 "metric_type": "l2",
                 "topn": 3
             }
         ]
     }'
echo ""

# Leave the server as it was found: drop the example database and its table.
echo -e '\n-- Drop example_db'
curl --request DELETE \
     --url http://localhost:23820/databases/example_db \
     --header 'accept: application/json' \
     --header 'content-type: application/json' \
     --data '{"drop_option": "ignore_if_not_exists"}'
echo ""

echo -e '\n-- Test done'
