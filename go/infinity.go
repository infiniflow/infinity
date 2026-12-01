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
	"fmt"
	"net"
	"time"

	"github.com/apache/thrift/lib/go/thrift"
	thriftapi "github.com/infiniflow/infinity-go-sdk/internal/thrift"
)

// ClientVersion is the version of this Go SDK client
// This should match the protocol version expected by the server
const ClientVersion = 37 // version: 0.7.5

// Connect creates a new connection to Infinity
// This is a factory function that creates the appropriate connection type based on the URI
// For now, only NetworkAddress (remote thrift connection) is supported
//
// Example:
//
//	conn, err := infinity.Connect(infinity.LocalHost)
//	if err != nil {
//	    log.Fatal(err)
//	}
//	defer conn.Disconnect()
func Connect(uri URI) (*InfinityConnection, error) {
	switch u := uri.(type) {
	case NetworkAddress:
		return NewInfinityConnectionWithConfig(u, &thrift.TConfiguration{})
	case UnixAddress:
		return NewInfinityConnectionUnix(string(u), &thrift.TConfiguration{})
	default:
		return nil, NewInfinityException(
			int(ErrorCodeInvalidServerAddress),
			fmt.Sprintf("Unknown uri type: %T", uri),
		)
	}
}

// InfinityConnection represents a connection to Infinity server
type InfinityConnection struct {
	uri         URI
	transport   thrift.TTransport
	client      *thriftapi.InfinityServiceClient
	sessionID   int64
	isConnected bool
	dbName      string
}

// NewInfinityConnection creates a new connection to Infinity server
func NewInfinityConnection(address NetworkAddress) (*InfinityConnection, error) {
	return NewInfinityConnectionWithConfig(address, &thrift.TConfiguration{})
}

// NewInfinityConnectionWithConfig creates a new connection to Infinity server with a custom thrift configuration.
func NewInfinityConnectionWithConfig(address NetworkAddress, conf *thrift.TConfiguration) (*InfinityConnection, error) {
	if conf == nil {
		conf = &thrift.TConfiguration{}
	}

	// Create thrift transport
	// Use TBufferedTransport for sync communication (matching Python's TBufferedTransport)
	transport := thrift.NewTSocketConf(fmt.Sprintf("%s:%d", address.IP, address.Port), conf)

	// Use buffered transport
	bufferedTransport := thrift.NewTBufferedTransport(transport, 8192)

	// Open transport
	if err := bufferedTransport.Open(); err != nil {
		return nil, NewInfinityException(
			transportErrorCode(err),
			fmt.Sprintf("Failed to connect to server at %s:%d: %v", address.IP, address.Port, err),
		)
	}
	return newConnection(address, bufferedTransport, conf)
}

// NewInfinityConnectionUnix connects over a unix domain socket.
//
// The wire is the same thrift protocol as the TCP path; only the dialer differs,
// so every `Database`/`Table` call works unchanged. This is how a host process
// reaches an embedded engine: the engine serves its own socket inside the
// host's data directory and dies with the host.
func NewInfinityConnectionUnix(path string, conf *thrift.TConfiguration) (*InfinityConnection, error) {
	if conf == nil {
		conf = &thrift.TConfiguration{}
	}
	if path == "" {
		return nil, NewInfinityException(
			int(ErrorCodeInvalidServerAddress),
			"unix socket path is empty",
		)
	}
	timeout := conf.SocketTimeout
	if timeout <= 0 {
		timeout = 10 * time.Second
	}
	raw, err := net.DialTimeout("unix", path, timeout)
	if err != nil {
		return nil, NewInfinityException(
			transportErrorCode(err),
			fmt.Sprintf("Failed to connect to unix socket %s: %v", path, err),
		)
	}
	// The connection is already dialled, so the transport is not opened again:
	// `TSocket.Open` on a socket built from a `net.Conn` reports "already
	// connected", and the buffered layer needs no opening of its own.
	bufferedTransport := thrift.NewTBufferedTransport(
		thrift.NewTSocketFromConnConf(raw, conf), 8192)
	return newConnection(UnixAddress(path), bufferedTransport, conf)
}

// newConnection finishes a connection over an open transport: protocol, client
// and the `Connect` handshake that yields the session id.
func newConnection(uri URI, bufferedTransport thrift.TTransport, conf *thrift.TConfiguration) (*InfinityConnection, error) {
	// Create binary protocol (matching Python's TBinaryProtocol)
	protocolFactory := thrift.NewTBinaryProtocolFactoryConf(conf)
	protocol := protocolFactory.GetProtocol(bufferedTransport)

	// Create client
	client := thriftapi.NewInfinityServiceClientProtocol(bufferedTransport, protocol, protocol)

	// Create connection object
	conn := &InfinityConnection{
		uri:         uri,
		transport:   bufferedTransport,
		client:      client,
		isConnected: true,
		dbName:      "default_db",
	}

	// Perform connect handshake with server
	ctx := context.Background()
	connectReq := thriftapi.NewConnectRequest()
	connectReq.ClientVersion = ClientVersion

	resp, err := client.Connect(ctx, connectReq)
	if err != nil {
		bufferedTransport.Close()
		return nil, NewInfinityException(
			transportErrorCode(err),
			fmt.Sprintf("Failed to connect: %v", err),
		)
	}

	// Check response error code
	if resp.ErrorCode != 0 {
		bufferedTransport.Close()
		return nil, NewInfinityException(
			int(resp.ErrorCode),
			fmt.Sprintf("Server rejected connection: %s", resp.ErrorMsg),
		)
	}

	// Store session ID from server
	conn.sessionID = resp.SessionID

	return conn, nil
}

// disconnectIOTimeout bounds the `Disconnect` round trip.
//
// The synchronous thrift client applies no deadline of its own: it takes a
// context, but the socket reads get their deadline from
// `TConfiguration.SocketTimeout`, which every caller of `Connect` leaves at
// zero ("no timeout"). So a peer that accepts the socket and then goes silent
// makes this call hang for ever, and the caller is the connection pool - under
// its lock, before this fix. The deadline is therefore enforced by closing the
// transport, which makes the pending read return instead of blocking.
// A `var` rather than a `const` so the test can lower it: the point is that
// the wait is bounded at all, not the specific number of seconds.
var disconnectIOTimeout = 5 * time.Second

// Disconnect closes the connection
func (c *InfinityConnection) Disconnect() (interface{}, error) {
	if !c.isConnected {
		return nil, NewInfinityException(int(ErrorCodeClientClose), "Connection already closed")
	}

	disconnectReq := thriftapi.NewCommonRequest()
	disconnectReq.SessionID = c.sessionID

	// Arm the deadline: close the transport when the budget runs out, so the
	// `Disconnect` read below cannot block for ever on a half-dead peer.
	done := make(chan struct{})
	go func() {
		timer := time.NewTimer(disconnectIOTimeout)
		defer timer.Stop()
		select {
		case <-timer.C:
			if c.transport != nil {
				// Closing the socket is what unblocks the read; the error the
				// RPC then reports is expected and logged like any other.
				c.transport.Close()
			}
		case <-done:
		}
	}()

	resp, err := c.client.Disconnect(context.Background(), disconnectReq)
	close(done)
	if err != nil {
		// Log error but still close transport
		fmt.Printf("Warning: error during disconnect: %v\n", err)
	} else if resp.ErrorCode != 0 {
		// Log server error but still close transport
		fmt.Printf("Warning: server error during disconnect: %s\n", resp.ErrorMsg)
	}

	// Close transport
	if c.transport != nil {
		c.transport.Close()
	}

	c.isConnected = false
	c.sessionID = 0
	return struct{}{}, nil
}

// IsConnected returns whether the connection is still active
func (c *InfinityConnection) IsConnected() bool {
	if !c.isConnected {
		return false
	}
	// Also check if the transport is still open
	if c.transport != nil && !c.transport.IsOpen() {
		c.isConnected = false
		return false
	}
	return true
}

// GetSessionID returns the session ID
func (c *InfinityConnection) GetSessionID() int64 {
	return c.sessionID
}

// SetSessionID adopts an existing session id on this connection.
//
// The reference keeps sessions in a static map keyed by id, so a client can
// reconnect and carry on in the session it opened on a previous socket; only
// `Disconnect` ends it. This is the setter that makes that possible.
func (c *InfinityConnection) SetSessionID(sessionID int64) {
	c.sessionID = sessionID
}

// CreateDatabase creates a new database
func (c *InfinityConnection) CreateDatabase(dbName string, conflictType ConflictType, comment string) (*Database, error) {
	if !c.isConnected {
		return nil, NewInfinityException(int(ErrorCodeClientClose), "Connection is closed")
	}

	// Convert ConflictType to CreateConflict
	var createConflict thriftapi.CreateConflict
	switch conflictType {
	case ConflictTypeIgnore:
		createConflict = thriftapi.CreateConflict_Ignore
	case ConflictTypeError:
		createConflict = thriftapi.CreateConflict_Error
	case ConflictTypeReplace:
		createConflict = thriftapi.CreateConflict_Replace
	default:
		return nil, NewInfinityException(int(ErrorCodeInvalidConflictType), "Invalid conflict type")
	}

	// Create request
	req := thriftapi.NewCreateDatabaseRequest()
	req.DbName = dbName
	req.SessionID = c.GetSessionID()
	req.CreateOption = &thriftapi.CreateOption{
		ConflictType: createConflict,
		Properties:   []*thriftapi.Property{}, // empty properties
	}
	req.DbComment = comment

	// Call thrift
	ctx := context.Background()
	resp, err := c.client.CreateDatabase(ctx, req)
	if err != nil {
		return nil, NewInfinityException(
			transportErrorCode(err),
			fmt.Sprintf("Failed to create database: %v", err),
		)
	}

	// Check response error code
	if resp.ErrorCode != 0 {
		return nil, NewInfinityException(
			int(resp.ErrorCode),
			fmt.Sprintf("Failed to create database: %s", resp.ErrorMsg),
		)
	}

	return &Database{conn: c, dbName: dbName}, nil
}

// ListDatabases lists all databases
func (c *InfinityConnection) ListDatabases() (interface{}, error) {
	if !c.isConnected {
		return nil, NewInfinityException(int(ErrorCodeClientClose), "Connection is closed")
	}

	// Create request
	req := thriftapi.NewListDatabaseRequest()
	req.SessionID = c.GetSessionID()

	// Call thrift
	ctx := context.Background()
	resp, err := c.client.ListDatabase(ctx, req)
	if err != nil {
		return nil, NewInfinityException(
			transportErrorCode(err),
			fmt.Sprintf("Failed to list databases: %v", err),
		)
	}

	// Check response error code
	if resp.ErrorCode != 0 {
		return nil, NewInfinityException(
			int(resp.ErrorCode),
			fmt.Sprintf("Failed to list databases: %s", resp.ErrorMsg),
		)
	}

	return resp, nil
}

// ShowDatabase shows details of a specific database
func (c *InfinityConnection) ShowDatabase(dbName string) (interface{}, error) {
	if !c.isConnected {
		return nil, NewInfinityException(int(ErrorCodeClientClose), "Connection is closed")
	}

	// Create request
	req := thriftapi.NewShowDatabaseRequest()
	req.DbName = dbName
	req.SessionID = c.GetSessionID()

	// Call thrift
	ctx := context.Background()
	resp, err := c.client.ShowDatabase(ctx, req)
	if err != nil {
		return nil, NewInfinityException(
			transportErrorCode(err),
			fmt.Sprintf("Failed to show database: %v", err),
		)
	}

	// Check response error code
	if resp.ErrorCode != 0 {
		return nil, NewInfinityException(
			int(resp.ErrorCode),
			fmt.Sprintf("Failed to show database: %s", resp.ErrorMsg),
		)
	}

	return resp, nil
}

// DropDatabase drops a database
func (c *InfinityConnection) DropDatabase(dbName string, conflictType ConflictType) (interface{}, error) {
	if !c.isConnected {
		return nil, NewInfinityException(int(ErrorCodeClientClose), "Connection is closed")
	}

	// Convert ConflictType to DropConflict
	var dropConflict thriftapi.DropConflict
	switch conflictType {
	case ConflictTypeIgnore:
		dropConflict = thriftapi.DropConflict_Ignore
	case ConflictTypeError:
		dropConflict = thriftapi.DropConflict_Error
	default:
		return nil, NewInfinityException(int(ErrorCodeInvalidConflictType), "Invalid conflict type for drop")
	}

	// Create request
	req := thriftapi.NewDropDatabaseRequest()
	req.DbName = dbName
	req.SessionID = c.GetSessionID()
	req.DropOption = &thriftapi.DropOption{
		ConflictType: dropConflict,
	}

	// Call thrift
	ctx := context.Background()
	resp, err := c.client.DropDatabase(ctx, req)
	if err != nil {
		return nil, NewInfinityException(
			transportErrorCode(err),
			fmt.Sprintf("Failed to drop database: %v", err),
		)
	}

	// Check response error code
	if resp.ErrorCode != 0 {
		return nil, NewInfinityException(
			int(resp.ErrorCode),
			fmt.Sprintf("Failed to drop database: %s", resp.ErrorMsg),
		)
	}

	return resp, nil
}

// GetDatabase gets a database object
func (c *InfinityConnection) GetDatabase(dbName string) (*Database, error) {
	if !c.isConnected {
		return nil, NewInfinityException(int(ErrorCodeClientClose), "Connection is closed")
	}

	// Create get database request
	req := thriftapi.NewGetDatabaseRequest()
	req.DbName = dbName
	req.SessionID = c.GetSessionID()

	// Call thrift
	ctx := context.Background()
	resp, err := c.client.GetDatabase(ctx, req)
	if err != nil {
		return nil, NewInfinityException(
			transportErrorCode(err),
			fmt.Sprintf("Failed to get database: %v", err),
		)
	}

	// Check response error code
	if resp.ErrorCode != 0 {
		return nil, NewInfinityException(
			int(resp.ErrorCode),
			fmt.Sprintf("Failed to get database: %s", resp.ErrorMsg),
		)
	}

	return &Database{conn: c, dbName: dbName}, nil
}

// ShowCurrentNode shows current node information
func (c *InfinityConnection) ShowCurrentNode() (interface{}, error) {
	if !c.isConnected {
		return nil, NewInfinityException(int(ErrorCodeClientClose), "Connection is closed")
	}

	// Create request
	req := thriftapi.NewShowCurrentNodeRequest()
	req.SessionID = c.GetSessionID()

	// Call thrift
	ctx := context.Background()
	resp, err := c.client.ShowCurrentNode(ctx, req)
	if err != nil {
		return nil, NewInfinityException(
			transportErrorCode(err),
			fmt.Sprintf("Failed to show current node: %v", err),
		)
	}

	// Check response error code
	if resp.ErrorCode != 0 {
		return nil, NewInfinityException(
			int(resp.ErrorCode),
			fmt.Sprintf("Failed to show current node: %s", resp.ErrorMsg),
		)
	}

	return resp, nil
}

// CreateDatabaseSnapshot creates a snapshot of a database
func (c *InfinityConnection) CreateDatabaseSnapshot(snapshotName string, dbName string) (interface{}, error) {
	if !c.isConnected {
		return nil, NewInfinityException(int(ErrorCodeClientClose), "Connection is closed")
	}

	// Create request
	req := thriftapi.NewCreateDatabaseSnapshotRequest()
	req.SessionID = c.GetSessionID()
	req.DbName = dbName
	req.SnapshotName = snapshotName

	// Call thrift
	ctx := context.Background()
	resp, err := c.client.CreateDatabaseSnapshot(ctx, req)
	if err != nil {
		return nil, NewInfinityException(
			transportErrorCode(err),
			fmt.Sprintf("Failed to create database snapshot: %v", err),
		)
	}

	// Check response error code
	if resp.ErrorCode != 0 {
		return nil, NewInfinityException(
			int(resp.ErrorCode),
			fmt.Sprintf("Failed to create database snapshot: %s", resp.ErrorMsg),
		)
	}

	return resp, nil
}

// RestoreDatabaseSnapshot restores a database from a snapshot
func (c *InfinityConnection) RestoreDatabaseSnapshot(snapshotName string) (interface{}, error) {
	if !c.isConnected {
		return nil, NewInfinityException(int(ErrorCodeClientClose), "Connection is closed")
	}

	// Create request
	req := thriftapi.NewRestoreSnapshotRequest()
	req.SessionID = c.GetSessionID()
	req.SnapshotName = snapshotName
	req.Scope = "database"

	// Call thrift
	ctx := context.Background()
	resp, err := c.client.RestoreSnapshot(ctx, req)
	if err != nil {
		return nil, NewInfinityException(
			transportErrorCode(err),
			fmt.Sprintf("Failed to restore database snapshot: %v", err),
		)
	}

	// Check response error code
	if resp.ErrorCode != 0 {
		return nil, NewInfinityException(
			int(resp.ErrorCode),
			fmt.Sprintf("Failed to restore database snapshot: %s", resp.ErrorMsg),
		)
	}

	return resp, nil
}

// CreateSystemSnapshot creates a system-wide snapshot
func (c *InfinityConnection) CreateSystemSnapshot(snapshotName string) (interface{}, error) {
	if !c.isConnected {
		return nil, NewInfinityException(int(ErrorCodeClientClose), "Connection is closed")
	}

	// Create request
	req := thriftapi.NewCreateSystemSnapshotRequest()
	req.SessionID = c.GetSessionID()
	req.SnapshotName = snapshotName

	// Call thrift
	ctx := context.Background()
	resp, err := c.client.CreateSystemSnapshot(ctx, req)
	if err != nil {
		return nil, NewInfinityException(
			transportErrorCode(err),
			fmt.Sprintf("Failed to create system snapshot: %v", err),
		)
	}

	// Check response error code
	if resp.ErrorCode != 0 {
		return nil, NewInfinityException(
			int(resp.ErrorCode),
			fmt.Sprintf("Failed to create system snapshot: %s", resp.ErrorMsg),
		)
	}

	return resp, nil
}

// RestoreSystemSnapshot restores the system from a snapshot
func (c *InfinityConnection) RestoreSystemSnapshot(snapshotName string) (interface{}, error) {
	if !c.isConnected {
		return nil, NewInfinityException(int(ErrorCodeClientClose), "Connection is closed")
	}

	// Create request
	req := thriftapi.NewRestoreSnapshotRequest()
	req.SessionID = c.GetSessionID()
	req.SnapshotName = snapshotName
	req.Scope = "system"

	// Call thrift
	ctx := context.Background()
	resp, err := c.client.RestoreSnapshot(ctx, req)
	if err != nil {
		return nil, NewInfinityException(
			transportErrorCode(err),
			fmt.Sprintf("Failed to restore system snapshot: %v", err),
		)
	}

	// Check response error code
	if resp.ErrorCode != 0 {
		return nil, NewInfinityException(
			int(resp.ErrorCode),
			fmt.Sprintf("Failed to restore system snapshot: %s", resp.ErrorMsg),
		)
	}

	return resp, nil
}

// ListSnapshots lists all snapshots
func (c *InfinityConnection) ListSnapshots() (interface{}, error) {
	if !c.isConnected {
		return nil, NewInfinityException(int(ErrorCodeClientClose), "Connection is closed")
	}

	// Create request
	req := thriftapi.NewListSnapshotsRequest()
	req.SessionID = c.GetSessionID()

	// Call thrift
	ctx := context.Background()
	resp, err := c.client.ListSnapshots(ctx, req)
	if err != nil {
		return nil, NewInfinityException(
			transportErrorCode(err),
			fmt.Sprintf("Failed to list snapshots: %v", err),
		)
	}

	// Check response error code
	if resp.ErrorCode != 0 {
		return nil, NewInfinityException(
			int(resp.ErrorCode),
			fmt.Sprintf("Failed to list snapshots: %s", resp.ErrorMsg),
		)
	}

	return resp, nil
}

// ShowSnapshot shows details of a specific snapshot
func (c *InfinityConnection) ShowSnapshot(snapshotName string) (interface{}, error) {
	if !c.isConnected {
		return nil, NewInfinityException(int(ErrorCodeClientClose), "Connection is closed")
	}

	// Create request
	req := thriftapi.NewShowSnapshotRequest()
	req.SessionID = c.GetSessionID()
	req.SnapshotName = snapshotName

	// Call thrift
	ctx := context.Background()
	resp, err := c.client.ShowSnapshot(ctx, req)
	if err != nil {
		return nil, NewInfinityException(
			transportErrorCode(err),
			fmt.Sprintf("Failed to show snapshot: %v", err),
		)
	}

	// Check response error code
	if resp.ErrorCode != 0 {
		return nil, NewInfinityException(
			int(resp.ErrorCode),
			fmt.Sprintf("Failed to show snapshot: %s", resp.ErrorMsg),
		)
	}

	return resp, nil
}

// DropSnapshot drops a snapshot
func (c *InfinityConnection) DropSnapshot(snapshotName string) (interface{}, error) {
	if !c.isConnected {
		return nil, NewInfinityException(int(ErrorCodeClientClose), "Connection is closed")
	}

	// Create request
	req := thriftapi.NewDropSnapshotRequest()
	req.SessionID = c.GetSessionID()
	req.SnapshotName = snapshotName

	// Call thrift
	ctx := context.Background()
	resp, err := c.client.DropSnapshot(ctx, req)
	if err != nil {
		return nil, NewInfinityException(
			transportErrorCode(err),
			fmt.Sprintf("Failed to drop snapshot: %v", err),
		)
	}

	// Check response error code
	if resp.ErrorCode != 0 {
		return nil, NewInfinityException(
			int(resp.ErrorCode),
			fmt.Sprintf("Failed to drop snapshot: %s", resp.ErrorMsg),
		)
	}

	return resp, nil
}

// Cleanup performs cleanup operations
func (c *InfinityConnection) Cleanup() (interface{}, error) {
	if !c.isConnected {
		return nil, NewInfinityException(int(ErrorCodeClientClose), "Connection is closed")
	}
	// TODO: Implement thrift call
	return nil, nil
}

// Optimize optimizes a table
func (c *InfinityConnection) Optimize(dbName string, tableName string) (interface{}, error) {
	if !c.isConnected {
		return nil, NewInfinityException(int(ErrorCodeClientClose), "Connection is closed")
	}
	// TODO: Implement thrift call
	return nil, nil
}

// TestCommand executes a test command
func (c *InfinityConnection) TestCommand(commandContent string) error {
	if !c.isConnected {
		return NewInfinityException(int(ErrorCodeClientClose), "Connection is closed")
	}
	// TODO: Implement thrift call
	return nil
}

// FlushData flushes data to disk
func (c *InfinityConnection) FlushData() error {
	if !c.isConnected {
		return NewInfinityException(int(ErrorCodeClientClose), "Connection is closed")
	}

	// Create request
	req := thriftapi.NewFlushRequest()
	req.SessionID = c.GetSessionID()
	req.FlushType = "data"

	// Call thrift
	ctx := context.Background()
	resp, err := c.client.Flush(ctx, req)
	if err != nil {
		return NewInfinityException(
			transportErrorCode(err),
			fmt.Sprintf("Failed to flush data: %v", err),
		)
	}

	// Check response error code
	if resp.ErrorCode != 0 {
		return NewInfinityException(
			int(resp.ErrorCode),
			fmt.Sprintf("Failed to flush data: %s", resp.ErrorMsg),
		)
	}

	return nil
}

// FlushCatalog flushes catalog to disk
func (c *InfinityConnection) FlushCatalog() error {
	if !c.isConnected {
		return NewInfinityException(int(ErrorCodeClientClose), "Connection is closed")
	}
	// TODO: Implement thrift call
	return nil
}

// SetConfig sets a configuration value
func (c *InfinityConnection) SetConfig(configName string, configValue interface{}) (interface{}, error) {
	if !c.isConnected {
		return nil, NewInfinityException(int(ErrorCodeClientClose), "Connection is closed")
	}

	// Convert configValue to thrift ConfigValue
	thriftConfigValue, err := configValueFromInterface(configValue)
	if err != nil {
		return nil, NewInfinityException(
			int(ErrorCodeInvalidParameterValue),
			fmt.Sprintf("Invalid config value: %v", err),
		)
	}

	// Create request
	req := thriftapi.NewSetConfigRequest()
	req.SessionID = c.GetSessionID()
	req.ConfigName = configName
	req.ConfigValue = thriftConfigValue

	// Call thrift
	ctx := context.Background()
	resp, err := c.client.SetConfig(ctx, req)
	if err != nil {
		return nil, NewInfinityException(
			transportErrorCode(err),
			fmt.Sprintf("Failed to set config: %v", err),
		)
	}

	// Check response error code
	if resp.ErrorCode != 0 {
		return nil, NewInfinityException(
			int(resp.ErrorCode),
			fmt.Sprintf("Failed to set config: %s", resp.ErrorMsg),
		)
	}

	return resp, nil
}

// ShowConfig shows a configuration value
func (c *InfinityConnection) ShowConfig(configName string) (*ConfigResponse, error) {
	if !c.isConnected {
		return nil, NewInfinityException(int(ErrorCodeClientClose), "Connection is closed")
	}

	// Create request
	req := thriftapi.NewShowConfigRequest()
	req.SessionID = c.GetSessionID()
	req.ConfigName = configName

	// Call thrift
	ctx := context.Background()
	resp, err := c.client.ShowConfig(ctx, req)
	if err != nil {
		return nil, NewInfinityException(
			transportErrorCode(err),
			fmt.Sprintf("Failed to show config: %v", err),
		)
	}

	// Check response error code
	if resp.ErrorCode != 0 {
		return nil, NewInfinityException(
			int(resp.ErrorCode),
			fmt.Sprintf("Failed to show config: %s", resp.ErrorMsg),
		)
	}

	// Extract config value from thrift ConfigValue
	var configValue interface{}
	if resp.ConfigValue != nil {
		if resp.ConfigValue.StringValue != nil {
			configValue = *resp.ConfigValue.StringValue
		} else if resp.ConfigValue.IntValue != nil {
			configValue = *resp.ConfigValue.IntValue
		} else if resp.ConfigValue.BoolValue != nil {
			configValue = *resp.ConfigValue.BoolValue
		} else if resp.ConfigValue.DoubleValue != nil {
			configValue = *resp.ConfigValue.DoubleValue
		} else {
			configValue = nil
		}
	} else {
		configValue = nil
	}

	return &ConfigResponse{
		ErrorCode:   ErrorCode(resp.ErrorCode),
		ErrorMsg:    resp.ErrorMsg,
		ConfigName:  resp.ConfigName,
		ConfigValue: configValue,
	}, nil
}

// ConfigResponse represents the response from show_config
type ConfigResponse struct {
	ErrorCode   ErrorCode
	ErrorMsg    string
	ConfigName  string
	ConfigValue interface{}
}

// configValueFromInterface converts a Go interface{} to a thrift ConfigValue
func configValueFromInterface(v interface{}) (*thriftapi.ConfigValue, error) {
	cv := thriftapi.NewConfigValue()
	switch val := v.(type) {
	case string:
		cv.StringValue = &val
	case int64:
		cv.IntValue = &val
	case int:
		// Convert int to int64
		i64 := int64(val)
		cv.IntValue = &i64
	case bool:
		cv.BoolValue = &val
	case float64:
		cv.DoubleValue = &val
	case float32:
		// Convert float32 to float64
		f64 := float64(val)
		cv.DoubleValue = &f64
	default:
		return nil, fmt.Errorf("unsupported config value type %T", v)
	}
	return cv, nil
}
