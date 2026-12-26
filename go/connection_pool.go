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
	"sync"
	"time"
)

// ConnectionPoolConfig contains configuration for the connection pool
type ConnectionPoolConfig struct {
	URI                 URI
	InitialSize         int           // Initial number of idle connections to create.
	MaxOpen             int           // Maximum total open connections.
	MaxIdle             int           // Maximum number of idle connections kept in the pool.
	MaxIdleTime         time.Duration // Maximum time a connection can be idle.
	HealthCheckInterval time.Duration // Interval for health checks (ignored).
}

// DefaultConnectionPoolConfig returns a default configuration
func DefaultConnectionPoolConfig(uri URI) ConnectionPoolConfig {
	return ConnectionPoolConfig{
		URI:                 uri,
		InitialSize:         0,
		MaxOpen:             10,
		MaxIdle:             2,
		MaxIdleTime:         30 * time.Minute,
		HealthCheckInterval: 5 * time.Minute,
	}
}

// PooledConnection wraps a connection with pool metadata
type PooledConnection struct {
	conn       *InfinityConnection
	createdAt  time.Time
	lastUsedAt time.Time
	inUse      bool
}

// ConnectionPool manages a pool of Infinity connections
type ConnectionPool struct {
	uri          URI
	config       ConnectionPoolConfig
	factory      func(URI) (*InfinityConnection, error)
	mu           sync.Mutex
	cond         *sync.Cond
	closed       bool
	available    []*PooledConnection
	createdCount int
	openingCount int
	connToPooled map[*InfinityConnection]*PooledConnection
}

// NewConnectionPool creates a new connection pool
func NewConnectionPool(config ConnectionPoolConfig, factory func(URI) (*InfinityConnection, error)) (*ConnectionPool, error) {
	if config.InitialSize < 0 {
		config.InitialSize = 0
	}
	if config.MaxIdleTime <= 0 {
		config.MaxIdleTime = 30 * time.Minute
	}
	if config.MaxOpen <= 0 {
		if config.InitialSize > 0 {
			config.MaxOpen = config.InitialSize
		} else {
			config.MaxOpen = 10
		}
	}
	if config.MaxIdle < 0 {
		config.MaxIdle = 0
	}
	if config.MaxIdle > config.MaxOpen {
		config.MaxIdle = config.MaxOpen
	}
	if config.InitialSize > config.MaxIdle {
		config.InitialSize = config.MaxIdle
	}
	if factory == nil {
		factory = Connect
	}

	pool := &ConnectionPool{
		uri:          config.URI,
		config:       config,
		factory:      factory,
		available:    make([]*PooledConnection, 0, config.MaxIdle),
		connToPooled: make(map[*InfinityConnection]*PooledConnection),
	}
	pool.cond = sync.NewCond(&pool.mu)

	// Create initial connections
	pool.mu.Lock()
	for i := 0; i < config.InitialSize; i++ {
		pooledConn, err := pool.createConnection()
		if err != nil {
			for conn := range pool.connToPooled {
				conn.Disconnect()
			}
			pool.connToPooled = make(map[*InfinityConnection]*PooledConnection)
			pool.available = nil
			pool.createdCount = 0
			pool.mu.Unlock()
			return nil, fmt.Errorf("failed to create initial connection %d: %w", i, err)
		}
		pool.registerConnection(pooledConn)
		pool.available = append(pool.available, pooledConn)
	}
	pool.mu.Unlock()

	return pool, nil
}

// createConnection creates a new pooled connection without registering it
func (p *ConnectionPool) createConnection() (*PooledConnection, error) {
	conn, err := p.factory(p.uri)
	if err != nil {
		return nil, err
	}

	now := time.Now()
	return &PooledConnection{
		conn:       conn,
		createdAt:  now,
		lastUsedAt: now,
	}, nil
}

// registerConnection adds a newly created connection to pool accounting.
// Caller must hold p.mu lock.
func (p *ConnectionPool) registerConnection(pooledConn *PooledConnection) {
	p.connToPooled[pooledConn.conn] = pooledConn
	p.createdCount++
}

// reserveOpenSlot claims capacity for a connection that will be opened outside the lock.
// Caller must hold p.mu lock.
func (p *ConnectionPool) reserveOpenSlot() bool {
	if p.createdCount+p.openingCount >= p.config.MaxOpen {
		return false
	}
	p.openingCount++
	return true
}

func (p *ConnectionPool) watchContext(ctx context.Context, done <-chan struct{}) {
	select {
	case <-ctx.Done():
		p.mu.Lock()
		p.cond.Broadcast()
		p.mu.Unlock()
	case <-done:
	}
}

func (p *ConnectionPool) pruneAvailableLocked() []*InfinityConnection {
	valid := p.available[:0]
	var dead []*InfinityConnection
	for _, pooledConn := range p.available {
		if !pooledConn.conn.IsConnected() || time.Since(pooledConn.lastUsedAt) > p.config.MaxIdleTime {
			if c := p.releaseLocked(pooledConn); c != nil {
				dead = append(dead, c)
			}
			continue
		}
		valid = append(valid, pooledConn)
	}
	p.available = valid
	return dead
}

func (p *ConnectionPool) closeDetached(dead []*InfinityConnection) {
	p.mu.Unlock()
	for _, c := range dead {
		c.Disconnect()
	}
	p.mu.Lock()
	for range dead {
		p.releaseSlot()
	}
}

// Get gets a connection from the pool.
// It blocks until a connection is available or the pool is closed.
func (p *ConnectionPool) Get() (*InfinityConnection, error) {
	return p.GetContext(context.Background())
}

// GetContext gets a connection from the pool with context
func (p *ConnectionPool) GetContext(ctx context.Context) (*InfinityConnection, error) {
	// Check if context is already done
	if err := ctx.Err(); err != nil {
		return nil, err
	}

	p.mu.Lock()
	defer p.mu.Unlock()

	done := make(chan struct{})
	defer close(done)
	go p.watchContext(ctx, done)

	for {
		if p.closed {
			return nil, NewInfinityException(int(ErrorCodeClientClose), "Connection pool is closed")
		}
		if err := ctx.Err(); err != nil {
			return nil, err
		}

		dead := p.pruneAvailableLocked()
		if len(dead) > 0 {
			// A dead connection's `Disconnect` still does a round trip; it runs
			// with the pool unlocked so other callers keep flowing, and each
			// slot is returned only once its socket has closed.
			p.closeDetached(dead)
		}

		if len(p.available) > 0 {
			pooledConn := p.available[len(p.available)-1]
			p.available = p.available[:len(p.available)-1]
			pooledConn.lastUsedAt = time.Now()
			pooledConn.inUse = true
			return pooledConn.conn, nil
		}

		if p.reserveOpenSlot() {
			p.mu.Unlock()
			pooledConn, err := p.createConnection()
			p.mu.Lock()
			p.openingCount--
			if err != nil {
				p.cond.Signal()
				return nil, err
			}
			if p.closed {
				// Outside the lock: even a bounded `Disconnect` is a round
				// trip, and the pool must not hold its mutex across one. The
				// deferred unlock at the top of this function releases it after
				// the re-lock below.
				p.mu.Unlock()
				pooledConn.conn.Disconnect()
				p.mu.Lock()
				p.cond.Signal()
				return nil, NewInfinityException(int(ErrorCodeClientClose), "Connection pool is closed")
			}
			if err := ctx.Err(); err != nil {
				p.mu.Unlock()
				pooledConn.conn.Disconnect()
				p.mu.Lock()
				p.cond.Signal()
				return nil, err
			}
			p.registerConnection(pooledConn)
			pooledConn.inUse = true
			return pooledConn.conn, nil
		}

		p.cond.Wait()
		if err := ctx.Err(); err != nil {
			return nil, err
		}
	}
}

// Put returns a connection to the pool
func (p *ConnectionPool) Put(conn *InfinityConnection) error {
	if conn == nil {
		return NewInfinityException(int(ErrorCodeInvalidParameterValue), "Cannot return nil connection to pool")
	}

	p.mu.Lock()

	if p.closed {
		// Close already detached and owns every connection it closed; one that
		// is still tracked here was detached by neither, so this call closes it.
		// The detach and the check happen together so `Close` and `Put` cannot
		// both decide to close the same connection - the generated Thrift client
		// is explicitly not safe for concurrent use, and two `Disconnect`s on it
		// race on `isConnected` and `sessionID`.
		own := p.detachLocked(conn)
		p.mu.Unlock()
		// Outside the lock: `Disconnect` is a network round trip, and the pool
		// must keep serving while it runs.
		if own {
			conn.Disconnect()
		}
		return NewInfinityException(int(ErrorCodeClientClose), "Connection pool is closed")
	}

	pooledConn, ok := p.connToPooled[conn]
	if !ok {
		p.mu.Unlock()
		conn.Disconnect()
		return NewInfinityException(int(ErrorCodeInvalidParameterValue), "Connection not from this pool")
	}

	// Check if connection is still valid
	if !conn.IsConnected() {
		detached := p.releaseLocked(pooledConn)
		p.mu.Unlock()
		if detached != nil {
			detached.Disconnect()
			p.mu.Lock()
			p.releaseSlot()
			p.mu.Unlock()
		}
		return NewInfinityException(int(ErrorCodeClientClose), "Connection is dead, removed from pool")
	}

	if !pooledConn.inUse {
		p.mu.Unlock()
		return NewInfinityException(int(ErrorCodeInvalidParameterValue), "Connection is already in pool (double release)")
	}

	// Release the connection back to the pool; if the idle list is at
	// MaxIdle capacity, close the excess connection instead of keeping it.
	pooledConn.lastUsedAt = time.Now()
	pooledConn.inUse = false
	if len(p.available) < p.config.MaxIdle {
		p.available = append(p.available, pooledConn)
		p.cond.Signal()
		p.mu.Unlock()
		return nil
	}

	// Over `MaxIdle`: this connection is going away. Take it out of the idle
	// list but keep it counted until its `Disconnect` returns - releasing the
	// slot first lets a concurrent `Get` reserve capacity for a replacement
	// while this socket is still open, so `MaxOpen` is briefly exceeded (with
	// `MaxOpen=1, MaxIdle=0` a `Put` followed by a `Get` left two sockets open).
	detached := pooledConn.conn
	owned := p.detachLocked(detached)
	p.mu.Unlock()
	if owned {
		detached.Disconnect()
		p.mu.Lock()
		p.releaseSlot()
		p.mu.Unlock()
	}
	return nil
}

// releaseSlot gives back one open slot and wakes a waiter. The caller holds
// `p.mu`; it runs **after** the socket has actually closed.
func (p *ConnectionPool) releaseSlot() {
	if p.createdCount > 0 {
		p.createdCount--
	}
	p.cond.Signal()
}

// detachLocked removes `conn` from the pool's tracking and reports whether this
// caller now owns closing it. The caller holds `p.mu`.
//
// It is the single decision point for "who disconnects this connection": a
// connection is closed by exactly the caller that finds it still tracked.
func (p *ConnectionPool) detachLocked(conn *InfinityConnection) bool {
	pooledConn, ok := p.connToPooled[conn]
	if !ok {
		return false
	}
	if pooledConn.conn != nil {
		pooledConn.conn = nil
	}
	delete(p.connToPooled, conn)
	return true
}

// releaseLocked detaches a pooled connection from the pool's tracking without
// closing it. The caller holds `p.mu` and closes the connection after
// releasing it, so the network round trip does not run under the lock.
func (p *ConnectionPool) releaseLocked(pooledConn *PooledConnection) *InfinityConnection {
	if pooledConn.conn == nil {
		return nil
	}
	conn := pooledConn.conn
	pooledConn.conn = nil
	delete(p.connToPooled, conn)
	// The slot is returned by the caller **after** `Disconnect` returns, so a
	// concurrent `Get` cannot open a replacement while this one is still open.
	// The caller disconnects after releasing the lock.
	return conn
}

// isClosed checks if the pool is closed
func (p *ConnectionPool) isClosed() bool {
	p.mu.Lock()
	defer p.mu.Unlock()
	return p.closed
}

// Close closes all connections in the pool
func (p *ConnectionPool) Close() error {
	p.mu.Lock()
	if p.closed {
		p.mu.Unlock()
		return NewInfinityException(int(ErrorCodeClientClose), "Connection pool already closed")
	}
	p.closed = true

	// Detach every connection under the lock, then close them outside it. A
	// `Disconnect` is a network round trip (bounded, but still a round trip);
	// holding the mutex across the whole set would stall every caller and,
	// with a slow peer, the whole close.
	doomed := make([]*InfinityConnection, 0, len(p.connToPooled))
	for conn := range p.connToPooled {
		doomed = append(doomed, conn)
	}
	// Clear maps and slices. A `Put` that raced this close sees `p.closed` and
	// asks `detachLocked` whether the connection is still tracked; once these
	// maps are cleared the answer is no, so only one of the two closes it.
	p.connToPooled = make(map[*InfinityConnection]*PooledConnection)
	p.available = nil
	p.createdCount = 0

	p.cond.Broadcast()
	p.mu.Unlock()

	for _, conn := range doomed {
		conn.Disconnect()
	}
	return nil
}

// Stats returns statistics about the pool
type PoolStats struct {
	TotalConnections     int
	AvailableConnections int
	InUseConnections     int
	Closed               bool
}

// Stats returns current pool statistics
func (p *ConnectionPool) Stats() PoolStats {
	p.mu.Lock()
	defer p.mu.Unlock()

	total := p.createdCount
	available := len(p.available)
	inUse := total - available

	return PoolStats{
		TotalConnections:     total,
		AvailableConnections: available,
		InUseConnections:     inUse,
		Closed:               p.closed,
	}
}

// Size returns the current number of connections in the pool
func (p *ConnectionPool) Size() int {
	p.mu.Lock()
	defer p.mu.Unlock()
	return p.createdCount
}

// Available returns the number of available connections in the pool
func (p *ConnectionPool) Available() int {
	p.mu.Lock()
	defer p.mu.Unlock()
	return len(p.available)
}
