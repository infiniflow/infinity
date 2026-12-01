## Copyright(C) 2025 InfiniFlow, Inc. All rights reserved.
##
## Licensed under the Apache License, Version 2.0 (the "License");
## you may not use this file except in compliance with the License.
## You may obtain a copy of the License at
##
##      https://www.apache.org/licenses/LICENSE-2.0
##
## Unless required by applicable law or agreed to in writing, software
## distributed under the License is distributed on an "AS IS" BASIS,
## WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
## See the License for the specific language governing permissions and
## limitations under the License.


# The example works in a database of its own: the DELETE below targets a table
# named `my_table`, and running that against `default_db` would delete a user's
# table that happens to share the name.
echo -e '-- Create example_db if it does not exist'
curl --request POST \
     --url http://localhost:23820/databases/example_db \
     --header 'accept: application/json' \
     --header 'content-type: application/json' \
     --data '{"create_option": "error"}' > /dev/null || {
  echo "example_db already exists; this example would drop it at the end, so" >&2
  echo "run it against a server that does not already have that database." >&2
  exit 1
}
echo ""

## Drop table 'my_table' if it already exists
echo -e '-- Drop table my_table if exists'
curl --request DELETE \
     --url http://localhost:23820/databases/example_db/tables/my_table \
     --header 'accept: application/json' \
     --header 'content-type: application/json' \
     --data '{"drop_option": "ignore_if_not_exists"}'

## Create table 'my_table'
echo -e '\n-- Create table my_table'
curl --request POST \
     --url http://localhost:23820/databases/example_db/tables/my_table \
     --header 'accept: application/json' \
     --header 'content-type: application/json' \
     --data '{
         "create_option": "ignore_if_exists",
         "fields": [
             {"name": "num", "type": "integer"},
             {"name": "body", "type": "varchar"},
             {"name": "vec", "type": "vector, 4, float"}
         ]
     }'

## Insert 3 rows into 'my_table'
echo -e '\n-- Insert 3 rows into my_table'
curl --request POST \
     --url http://localhost:23820/databases/example_db/tables/my_table/docs \
     --header 'accept: application/json' \
     --header 'content-type: application/json' \
     --data '[
         {"num": 1, "body": "没有必要且有害的", "vec": [1.0, 1.2, 0.8, 0.9]},
         {"num": 2, "body": "有害藻华办公室", "vec": [4.0, 4.2, 4.3, 4.5]},
         {"num": 3, "body": "布隆过滤器是一种空间高效的「概率型数据结构」，由伯顿·霍华德·布隆于 1970 年提出，用于判断一个元素是否属于某个集合。", "vec": [4.0, 4.2, 4.3, 4.5]},
         {"num": 4, "body": "美国美式足球联合会（AFC）是美国国家橄榄球联盟（NFL）的两个联合会之一，另一个是国家美式足球联合会（NFC）；两个联合会各有 16 支球队，共同组成 NFL 的 32 支球队。", "vec": [4.0, 4.2, 4.3, 4.5]}
     ]'

## Create fulltext index on 'body' column. The Chinese analyzer segments the
## text into Chinese words; without it a Chinese body would be one token.
echo -e '\n-- Create fulltext index on body column (chinese analyzer)'
curl --request POST \
     --url http://localhost:23820/databases/example_db/tables/my_table/indexes/my_index \
     --header 'accept: application/json' \
     --header 'content-type: application/json' \
     --data '{
         "create_option": "error",
         "fields": ["body"],
         "index": {
             "type": "fulltext",
             "analyzer": "chinese"
         }
     }'

## Define search queries (Chinese words the indexed bodies contain)
questions=(
    "布隆过滤器"      # single word
    "检索 索引"       # OR of two words
    '"全文检索"'      # phrase
    "空间高效"        # two adjacent words
    "联合会"          # word appearing once
)

## Execute search queries
for question in "${questions[@]}"; do
    echo -e "\n-- Query: $question"
    # The phrase queries below contain double quotes; they have to be escaped
    # for JSON or the server answers `{"error":"bad json"}`.
    escaped=${question//\"/\\\"}
    curl --silent --request GET \
         --url http://localhost:23820/databases/example_db/tables/my_table/docs \
         --header 'accept: application/json' \
         --header 'content-type: application/json' \
         --data "$(printf '{
             "output": ["num", "body", "_score"],
             "highlight": ["body"],
             "search": [
                 {
                     "match_method": "text",
                     "fields": "body",
                     "matching_text": "%s",
                     "topn": 10
                 }
             ]
         }' "$escaped")"
    echo
done

# Leave the server as it was found: drop the example database and its table.
echo -e '\n-- Drop example_db'
curl --request DELETE \
     --url http://localhost:23820/databases/example_db \
     --header 'accept: application/json' \
     --header 'content-type: application/json' \
     --data '{"drop_option": "ignore_if_not_exists"}'
echo ""

echo -e "\n-- Test done"
