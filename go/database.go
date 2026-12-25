// Copyright(C) 2026 InfiniFlow, Inc. All rights reserved.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//      https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

package infinity

import (
	"context"

	thriftapi "github.com/infiniflow/infinity-go-sdk/internal/thrift"
)

// ColumnConstraint represents a constraint on a column
type ColumnConstraint string

const (
	ConstraintPrimaryKey ColumnConstraint = "PRIMARY KEY"
	ConstraintUnique     ColumnConstraint = "UNIQUE"
	ConstraintNotNull    ColumnConstraint = "NOT NULL"
	ConstraintNull       ColumnConstraint = "NULL"
)

// ColumnDefinition defines a column in a table
type ColumnDefinition struct {
	Name        string
	DataType    string
	Constraints []ColumnConstraint
	Default     interface{}
	Comment     string
}

// TableSchema defines the schema of a table
type TableSchema []*ColumnDefinition

// Database represents a database for operations
type Database struct {
	conn   *InfinityConnection
	dbName string
}

// CreateTable creates a new table
func (d *Database) CreateTable(tableName string, columnsDefinition TableSchema, conflictType ConflictType) (*Table, error) {
	if d.conn == nil || !d.conn.IsConnected() {
		return nil, NewInfinityException(int(ErrorCodeClientClose), "Connection is closed")
	}

	// Convert ConflictType to CreateConflict
	createConflict, err := toCreateConflict(conflictType)
	if err != nil {
		return nil, err
	}

	// Convert column definitions to thrift ColumnDefs
	columnDefs, err := buildColumnDefs(columnsDefinition)
	if err != nil {
		return nil, err
	}

	// Create request
	req := thriftapi.NewCreateTableRequest()
	req.DbName = d.dbName
	req.TableName = tableName
	req.SessionID = d.conn.GetSessionID()
	req.ColumnDefs = columnDefs
	req.CreateOption = &thriftapi.CreateOption{
		ConflictType: createConflict,
	}

	// Call thrift
	ctx := context.Background()
	_, err = callThriftMethod("create table", ctx, d.conn.client.CreateTable, req)
	if err != nil {
		return nil, err
	}

	return &Table{db: d, tableName: tableName}, nil
}

// DropTable drops a table
func (d *Database) DropTable(tableName string, conflictType ConflictType) (interface{}, error) {
	if d.conn == nil || !d.conn.IsConnected() {
		return nil, NewInfinityException(int(ErrorCodeClientClose), "Connection is closed")
	}

	// Convert ConflictType to DropConflict
	dropConflict, err := toDropConflict(conflictType, "Invalid conflict type for drop")
	if err != nil {
		return nil, err
	}

	// Create request
	req := thriftapi.NewDropTableRequest()
	req.DbName = d.dbName
	req.TableName = tableName
	req.SessionID = d.conn.GetSessionID()
	req.DropOption = &thriftapi.DropOption{
		ConflictType: dropConflict,
	}

	// Call thrift
	ctx := context.Background()
	resp, err := callThriftMethod("drop table", ctx, d.conn.client.DropTable, req)
	if err != nil {
		return nil, err
	}

	return resp, nil
}

// ListTables lists all tables
func (d *Database) ListTables() (interface{}, error) {
	if d.conn == nil || !d.conn.IsConnected() {
		return nil, NewInfinityException(int(ErrorCodeClientClose), "Connection is closed")
	}

	// Create request
	req := thriftapi.NewListTableRequest()
	req.DbName = d.dbName
	req.SessionID = d.conn.GetSessionID()

	// Call thrift
	ctx := context.Background()
	resp, err := callThriftMethod("list tables", ctx, d.conn.client.ListTable, req)
	if err != nil {
		return nil, err
	}

	return resp, nil
}

// ShowTable shows table details
func (d *Database) ShowTable(tableName string) (interface{}, error) {
	if d.conn == nil || !d.conn.IsConnected() {
		return nil, NewInfinityException(int(ErrorCodeClientClose), "Connection is closed")
	}

	// Create request
	req := thriftapi.NewShowTableRequest()
	req.DbName = d.dbName
	req.TableName = tableName
	req.SessionID = d.conn.GetSessionID()

	// Call thrift
	ctx := context.Background()
	resp, err := callThriftMethod("show table", ctx, d.conn.client.ShowTable, req)
	if err != nil {
		return nil, err
	}

	return resp, nil
}

// GetTable gets a table object
func (d *Database) GetTable(tableName string) (*Table, error) {
	if d.conn == nil || !d.conn.IsConnected() {
		return nil, NewInfinityException(int(ErrorCodeClientClose), "Connection is closed")
	}

	// Create get table request
	req := thriftapi.NewGetTableRequest()
	req.DbName = d.dbName
	req.TableName = tableName
	req.SessionID = d.conn.GetSessionID()

	// Call thrift
	ctx := context.Background()
	_, err := callThriftMethod("get table", ctx, d.conn.client.GetTable, req)
	if err != nil {
		return nil, err
	}

	return &Table{db: d, tableName: tableName}, nil
}

// CreateTableSnapshot creates a snapshot of a table
func (d *Database) CreateTableSnapshot(snapshotName string, tableName string) (interface{}, error) {
	if d.conn == nil {
		return nil, NewInfinityException(int(ErrorCodeClientClose), "Connection is nil")
	}

	if !d.conn.IsConnected() {
		return nil, NewInfinityException(int(ErrorCodeClientClose), "Connection is closed")
	}

	// Create request
	req := thriftapi.NewCreateTableSnapshotRequest()
	req.SessionID = d.conn.GetSessionID()
	req.DbName = d.dbName
	req.TableName = tableName
	req.SnapshotName = snapshotName

	// Call thrift
	ctx := context.Background()
	resp, err := callThriftMethod("create table snapshot", ctx, d.conn.client.CreateTableSnapshot, req)
	if err != nil {
		return nil, err
	}

	return resp, nil
}

// RestoreTableSnapshot restores a table from a snapshot
func (d *Database) RestoreTableSnapshot(snapshotName string) (interface{}, error) {
	if d.conn == nil {
		return nil, NewInfinityException(int(ErrorCodeClientClose), "Connection is nil")
	}

	if !d.conn.IsConnected() {
		return nil, NewInfinityException(int(ErrorCodeClientClose), "Connection is closed")
	}

	// Create request
	req := thriftapi.NewRestoreSnapshotRequest()
	req.SessionID = d.conn.GetSessionID()
	req.SnapshotName = snapshotName
	req.Scope = "table"

	// Call thrift
	ctx := context.Background()
	resp, err := callThriftMethod("restore table snapshot", ctx, d.conn.client.RestoreSnapshot, req)
	if err != nil {
		return nil, err
	}

	return resp, nil
}
