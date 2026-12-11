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
	"net"
	"sync"
	"testing"
	"time"

	"github.com/apache/thrift/lib/go/thrift"
	thriftapi "github.com/infiniflow/infinity-go-sdk/internal/thrift"
)

func TestPutDeadConnectionReturnsSlot(t *testing.T) {
	first := silentPeer(t)
	replacement := silentPeer(t)
	connections := []*InfinityConnection{first, replacement}
	pool, err := NewConnectionPool(ConnectionPoolConfig{MaxOpen: 1, MaxIdle: 1}, func(URI) (*InfinityConnection, error) {
		conn := connections[0]
		connections = connections[1:]
		return conn, nil
	})
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() {
		_ = first.transport.Close()
		_ = replacement.transport.Close()
		first.IsConnected()
		replacement.IsConnected()
		_ = pool.Close()
	})
	ctx, cancel := context.WithTimeout(context.Background(), 2*time.Second)
	defer cancel()
	conn, err := pool.GetContext(ctx)
	if err != nil {
		t.Fatal(err)
	}
	if err := conn.transport.Close(); err != nil {
		t.Fatal(err)
	}
	if err := pool.Put(conn); err == nil {
		t.Fatal("Put accepted a dead connection")
	}
	if got := pool.Stats().TotalConnections; got != 0 {
		t.Fatalf("the dead connection still occupies a slot: total = %d", got)
	}
	conn, err = pool.GetContext(ctx)
	if err != nil {
		t.Fatalf("checkout after returning a dead connection: %v", err)
	}
	if conn != replacement {
		t.Fatal("checkout did not get the replacement connection")
	}
}

// silentPeer accepts the TCP connection and then never answers, which is the
// peer that used to hold `Disconnect` - and the pool's lock under it - for
// ever: the synchronous client sets no read deadline of its own.
func silentPeer(t *testing.T) *InfinityConnection {
	t.Helper()
	ln, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatalf("listen: %v", err)
	}
	t.Cleanup(func() { _ = ln.Close() })
	go func() {
		for {
			c, err := ln.Accept()
			if err != nil {
				return
			}
			_ = c // accepted, never read
		}
	}()
	addr := ln.Addr().(*net.TCPAddr)
	conf := &thrift.TConfiguration{}
	transport := thrift.NewTBufferedTransport(
		thrift.NewTSocketConf(addr.String(), conf), 8192)
	if err := transport.Open(); err != nil {
		t.Fatalf("open: %v", err)
	}
	protocolFactory := thrift.NewTBinaryProtocolFactoryConf(conf)
	protocol := protocolFactory.GetProtocol(transport)
	return &InfinityConnection{
		uri:         NetworkAddress{IP: addr.IP.String(), Port: addr.Port},
		transport:   transport,
		client:      thriftapi.NewInfinityServiceClientProtocol(transport, protocol, protocol),
		isConnected: true,
		sessionID:   1,
	}
}

// A connection whose peer stopped answering must still disconnect within the
// budget: `Close` below runs the pool's teardown, which called this under its
// own mutex.
func TestDisconnectIsBoundedOnASilentPeer(t *testing.T) {
	restore := disconnectIOTimeout
	disconnectIOTimeout = 300 * time.Millisecond
	defer func() { disconnectIOTimeout = restore }()

	conn := silentPeer(t)
	done := make(chan struct{})
	start := time.Now()
	go func() {
		defer close(done)
		_, _ = conn.Disconnect()
	}()
	select {
	case <-done:
	case <-time.After(5 * time.Second):
		t.Fatalf("Disconnect did not return within 5s (budget %v)", disconnectIOTimeout)
	}
	if d := time.Since(start); d > 3*time.Second {
		t.Fatalf("Disconnect took %v", d)
	}
	if conn.IsConnected() {
		t.Fatal("connection still reports connected")
	}
}

// `Close` must not hold the pool lock while it round-trips: with a silent peer
// the round trip costs the whole `disconnectIOTimeout`, and every caller of the
// pool - `Stats`, `Get`, `Put` - would wait that long if the mutex were held.
func TestPoolCloseDoesNotHoldTheLockAcrossDisconnect(t *testing.T) {
	restore := disconnectIOTimeout
	disconnectIOTimeout = 2 * time.Second
	defer func() { disconnectIOTimeout = restore }()

	first := silentPeer(t)
	pool, err := NewConnectionPool(
		ConnectionPoolConfig{URI: NetworkAddress{}, InitialSize: 0, MaxOpen: 4, MaxIdle: 2},
		nil,
	)
	if err != nil {
		t.Fatalf("pool: %v", err)
	}
	pool.factory = func(URI) (*InfinityConnection, error) {
		return nil, NewInfinityException(int(ErrorCodeInvalidServerAddress), "no server in this test")
	}
	pool.mu.Lock()
	pool.registerConnection(&PooledConnection{
		conn:       first,
		createdAt:  time.Now(),
		lastUsedAt: time.Now(),
	})
	pool.mu.Unlock()

	closed := make(chan struct{})
	start := time.Now()
	go func() {
		defer close(closed)
		_ = pool.Close()
	}()

	// Sample well inside the disconnect window. `Close` enters `Disconnect`
	// immediately, so a 200 ms offset guarantees it is inside the call.
	time.Sleep(200 * time.Millisecond)
	sampleStart := time.Now()
	pool.Stats()
	held := time.Since(sampleStart)
	if held > 500*time.Millisecond {
		t.Fatalf("Stats took %v while Close was disconnecting: the pool lock is held across the round trip", held)
	}

	select {
	case <-closed:
	case <-time.After(disconnectIOTimeout + 5*time.Second):
		t.Fatal("Close did not return")
	}
	t.Logf("Close returned after %v, Stats sampled in %v during it", time.Since(start), held)
}

// A connection is closed by exactly one owner, however `Put` and `Close`
// interleave: the generated Thrift client is not safe for concurrent use, and
// two `Disconnect`s on it race on `isConnected` and `sessionID`.
func TestPutAndCloseHaveOneTeardownOwner(t *testing.T) {
	conn := silentPeer(t)
	pool, err := NewConnectionPool(
		ConnectionPoolConfig{MaxOpen: 1, MaxIdle: 1},
		func(URI) (*InfinityConnection, error) { return nil, nil },
	)
	if err != nil {
		t.Fatalf("new pool: %v", err)
	}
	pool.registerConnection(&PooledConnection{conn: conn, inUse: true})

	// Both paths run; `-race` turns a double `Disconnect` on the client into a
	// report, and the second caller returns without touching it.
	var wg sync.WaitGroup
	wg.Add(1)
	go func() {
		defer wg.Done()
		_ = pool.Put(conn)
	}()
	_ = pool.Close()
	wg.Wait()
}

// The slot for a connection over `MaxIdle` is returned only after its socket
// closes, so `MaxOpen` is never exceeded while a `Disconnect` is in flight.
func TestOverCapacityCloseKeepsItsSlotUntilTheSocketCloses(t *testing.T) {
	restore := disconnectIOTimeout
	disconnectIOTimeout = 1500 * time.Millisecond
	defer func() { disconnectIOTimeout = restore }()

	// The peer is silent, so `Disconnect` blocks for `disconnectIOTimeout`; the
	// pool is observed *while* that call is in flight.
	conn := silentPeer(t)
	// `MaxIdle=0` sends every returned connection down the close path;
	// `MaxOpen=1` must then stay fully consumed until that close returns.
	pool, err := NewConnectionPool(
		ConnectionPoolConfig{MaxOpen: 1, MaxIdle: 0},
		func(URI) (*InfinityConnection, error) { return nil, nil },
	)
	if err != nil {
		t.Fatalf("new pool: %v", err)
	}
	pool.registerConnection(&PooledConnection{conn: conn, inUse: true})

	done := make(chan struct{})
	go func() {
		_ = pool.Put(conn)
		close(done)
	}()
	// The peer never answers, so `Disconnect` sits for the whole timeout. Poll
	// while it runs: the slot must still be counted, because the socket is
	// still open.
	deadline := time.Now().Add(disconnectIOTimeout / 2)
	for time.Now().Before(deadline) {
		if got := pool.Stats().TotalConnections; got != 1 {
			t.Fatalf("slot released while the socket was still closing: %d", got)
		}
		time.Sleep(20 * time.Millisecond)
	}
	<-done
	if got := pool.Stats().TotalConnections; got != 0 {
		t.Fatalf("slot was not returned after the close: %d", got)
	}
}
