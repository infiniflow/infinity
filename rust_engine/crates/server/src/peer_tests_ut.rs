use super::*;

fn leader(cluster: &ClusterManager, now: u64) {
    cluster
        .init_as_leader("leader0", "127.0.0.1", 23817, now)
        .unwrap();
}

fn service_pair() -> (
    Arc<ClusterManager>,
    Arc<PeerServerThriftService>,
    Arc<RecordingLogSink>,
) {
    let cluster = Arc::new(ClusterManager::new());
    let sink = Arc::new(RecordingLogSink::default());
    let service = Arc::new(PeerServerThriftService::new(cluster.clone(), sink.clone()));
    (cluster, service, sink)
}

fn follower_request(name: &str, port: i64) -> RegisterRequest {
    RegisterRequest {
        node_name: name.to_string(),
        node_type: NodeType::Follower,
        node_ip: "127.0.0.2".to_string(),
        node_port: port,
        txn_timestamp: 100,
    }
}

fn heartbeat_request(name: &str, port: i64, txn: i64) -> HeartBeatRequest {
    HeartBeatRequest {
        node_name: name.to_string(),
        node_type: NodeType::Follower,
        node_ip: "127.0.0.2".to_string(),
        node_port: port,
        txn_timestamp: txn,
    }
}

#[test]
fn register_and_heartbeat_follow_the_cpp_leader_rules() {
    let (cluster, service, _sink) = service_pair();
    leader(&cluster, 100);

    let registered = service.register(&follower_request("follower0", 23818), 100);
    assert_eq!(registered.error_code, 0);
    assert_eq!(registered.leader_name, "leader0");
    assert_eq!(registered.heart_beat_interval, 1000);
    assert_eq!(cluster.node_count(), 1);

    // Duplicate name and duplicate address are rejected.
    let duplicate = service.register(&follower_request("follower0", 23818), 101);
    assert_eq!(duplicate.error_code, error_code::DUPLICATE_NODE);

    let same_address = service.register(
        &RegisterRequest {
            node_ip: "127.0.0.1".to_string(),
            node_port: 23817,
            ..follower_request("follower1", 23819)
        },
        101,
    );
    assert_eq!(same_address.error_code, error_code::INVALID_SERVER_ADDRESS);

    // Heartbeat updates txn_ts and the heartbeat counter.
    let beat = service.heartbeat(&heartbeat_request("follower0", 23818, 120), 101);
    assert_eq!(beat.error_code, 0);
    assert_eq!(beat.sender_status, NodeStatus::Alive);
    assert_eq!(beat.leader_term, 0);
    let node = cluster.get_node_info_by_name("follower0").unwrap();
    assert_eq!(node.txn_ts(), 120);
    assert_eq!(node.heartbeat_count(), 1);
    assert_eq!(node.node_status(), NodeStatus::Alive);

    // A node silent for more than four seconds becomes kTimeout.
    assert!(cluster.check_heartbeat(104).unwrap().is_empty());
    assert_eq!(cluster.check_heartbeat(106).unwrap(), vec!["follower0"]);
    assert_eq!(
        cluster
            .get_node_info_by_name("follower0")
            .unwrap()
            .node_status(),
        NodeStatus::Timeout
    );

    // A later heartbeat keeps the status at kTimeout (C++ only refreshes ts).
    let beat = service.heartbeat(&heartbeat_request("follower0", 23818, 121), 107);
    assert_eq!(beat.sender_status, NodeStatus::Alive);
    assert_eq!(
        cluster
            .get_node_info_by_name("follower0")
            .unwrap()
            .node_status(),
        NodeStatus::Timeout
    );
}

#[test]
fn heartbeat_rejects_unknown_moved_and_non_leader_nodes() {
    let (cluster, service, _sink) = service_pair();
    leader(&cluster, 100);
    service.register(&follower_request("follower0", 23818), 100);

    let unknown = service.heartbeat(&heartbeat_request("missing", 23820, 1), 101);
    assert_eq!(unknown.error_code, error_code::NOT_REGISTERED);
    assert_eq!(unknown.sender_status, NodeStatus::LostConnection);

    let moved = service.heartbeat(&heartbeat_request("follower0", 29999, 1), 101);
    assert_eq!(moved.error_code, error_code::NODE_INFO_UPDATED);
    assert_eq!(moved.sender_status, NodeStatus::Timeout);

    // Only leaders accept peer requests.
    let reader = Arc::new(ClusterManager::new());
    reader
        .init_as_follower("follower0", "127.0.0.2", 23818, "127.0.0.1", 23817, 100)
        .unwrap();
    let sink = Arc::new(RecordingLogSink::default());
    let reader_service = PeerServerThriftService::new(reader.clone(), sink);
    let rejected = reader_service.register(&follower_request("x", 1), 100);
    assert_eq!(rejected.error_code, error_code::INVALID_NODE_ROLE);
    let rejected = reader_service.heartbeat(&heartbeat_request("x", 1, 0), 100);
    assert_eq!(rejected.error_code, error_code::INVALID_NODE_ROLE);
    assert_eq!(rejected.sender_status, NodeStatus::Removed);
}

#[test]
fn follower_limit_is_faithful_to_the_cpp_off_by_one_check() {
    let (cluster, service, _sink) = service_pair();
    leader(&cluster, 100);

    for (index, port) in (23818..23821).enumerate() {
        let response = service.register(&follower_request(&format!("f{index}"), port), 100);
        assert_eq!(response.error_code, 0, "follower {index} should register");
    }
    // 3 followers exist; 3 + 1 == follower_limit(4) -> rejected.
    let fourth = service.register(&follower_request("f3", 23821), 100);
    assert_eq!(fourth.error_code, error_code::TOO_MANY_FOLLOWER);

    // Admin/leader cannot register as a reader.
    let mut admin = follower_request("admin", 23822);
    admin.node_type = NodeType::Admin;
    assert_eq!(
        service.register(&admin, 100).error_code,
        error_code::INVALID_NODE_ROLE
    );

    assert_eq!(cluster.follower_limit(), 4);
    assert!(cluster.set_follower_number(6).is_err());
    cluster.set_follower_number(2).unwrap();
    assert_eq!(cluster.follower_limit(), 2);
}

#[test]
fn unregister_and_uninit_produce_the_cpp_tasks() {
    let (cluster, service, _sink) = service_pair();
    leader(&cluster, 100);
    service.register(&follower_request("follower0", 23818), 100);

    let missing = service.unregister(&UnregisterRequest {
        node_name: "missing".to_string(),
    });
    assert_eq!(missing.error_code, error_code::NOT_EXIST_NODE);

    let removed = service.unregister(&UnregisterRequest {
        node_name: "follower0".to_string(),
    });
    assert_eq!(removed.error_code, 0);
    assert_eq!(cluster.node_count(), 0);

    // Follower uninit returns the unregister task when the leader is alive.
    let reader = ClusterManager::new();
    reader
        .init_as_follower("follower1", "127.0.0.2", 23819, "127.0.0.1", 23817, 100)
        .unwrap();
    reader
        .apply_register_response(
            &RegisterResponse {
                leader_name: "leader0".to_string(),
                leader_term: 7,
                heart_beat_interval: 1000,
                ..RegisterResponse::default()
            },
            100,
        )
        .unwrap();
    let task = reader.uninit(false).expect("unregister task");
    assert_eq!(task.to_string(), "unregister@follower1");
    assert_eq!(reader.role(), NodeRole::UnInitialized);
    assert!(reader.uninit(false).is_none());
}

#[test]
fn follower_registration_and_heartbeat_state_machine() {
    let cluster = ClusterManager::new();
    cluster
        .init_as_follower("follower0", "127.0.0.2", 23818, "127.0.0.1", 23817, 100)
        .unwrap();

    // A zero heartbeat interval from the leader falls back to 1000 ms.
    cluster
        .apply_register_response(
            &RegisterResponse {
                leader_name: "leader0".to_string(),
                leader_term: 3,
                heart_beat_interval: 0,
                ..RegisterResponse::default()
            },
            101,
        )
        .unwrap();
    assert_eq!(cluster.heartbeat_interval_ms(), 1000);
    let leader = cluster.leader_node().unwrap();
    assert_eq!(leader.node_name(), "leader0");
    assert_eq!(leader.node_status(), NodeStatus::Alive);
    assert_eq!(leader.leader_term(), 3);

    // The two other nodes sent by the leader replace the local view.
    let other_a = NodeInfo::new(
        NodeRole::Follower,
        NodeStatus::Alive,
        "follower1",
        "127.0.0.3",
        23819,
        10,
        101,
    );
    let other_b = NodeInfo::new(
        NodeRole::Learner,
        NodeStatus::Alive,
        "learner0",
        "127.0.0.4",
        23820,
        11,
        101,
    );
    cluster
        .apply_heartbeat_response(
            &HeartBeatResponse {
                leader_term: 4,
                other_nodes: vec![other_a, other_b.clone()],
                sender_status: NodeStatus::Alive,
                ..HeartBeatResponse::default()
            },
            102,
        )
        .unwrap();
    assert_eq!(cluster.this_node().unwrap().heartbeat_count(), 1);
    assert_eq!(cluster.node_count(), 2);

    // The next heartbeat only reports one node; the missing one is removed.
    cluster
        .apply_heartbeat_response(
            &HeartBeatResponse {
                leader_term: 5,
                other_nodes: vec![other_b],
                sender_status: NodeStatus::Alive,
                ..HeartBeatResponse::default()
            },
            103,
        )
        .unwrap();
    assert_eq!(cluster.node_count(), 1);
    assert!(cluster.get_node_info_by_name("follower1").is_err());

    // A kNotRegistered error copies the leader's sender status; any other
    // error marks the leader as timed out.
    let failed = cluster.apply_heartbeat_response(
        &HeartBeatResponse {
            error_code: error_code::NOT_REGISTERED,
            error_msg: "gone".to_string(),
            sender_status: NodeStatus::Removed,
            ..HeartBeatResponse::default()
        },
        104,
    );
    assert!(failed.is_err());
    assert_eq!(
        cluster.leader_node().unwrap().node_status(),
        NodeStatus::Removed
    );
}

#[test]
fn heartbeat_scheduler_uses_injected_time() {
    let mut scheduler = HeartbeatScheduler::new(1000);
    assert!(!scheduler.take_tick(0), "not running yet");

    scheduler.start(0);
    assert!(!scheduler.take_tick(999));
    assert!(scheduler.take_tick(1000));
    assert!(!scheduler.take_tick(1500));
    assert!(scheduler.take_tick(2000), "late wake still fires once");

    scheduler.set_interval_ms(500);
    assert!(!scheduler.take_tick(2400), "only 400ms since the last tick");
    assert!(scheduler.take_tick(2500));
    scheduler.stop();
    assert!(!scheduler.take_tick(10_000));
}

#[test]
fn task_completion_and_string_rendering_match_cpp() {
    let terminate = TerminatePeerTask::new(false);
    assert!(!terminate.is_complete());
    terminate.complete();
    terminate.wait();
    assert!(terminate.is_complete());
    assert_eq!(terminate.to_string(), "terminate");

    // Async waits return immediately even before completion.
    let async_task = TerminatePeerTask::new(true);
    async_task.wait();
    assert!(async_task.is_complete());

    let register = RegisterPeerTask::new("f1", NodeRole::Follower, "10.0.0.2", 100, 7);
    assert_eq!(register.to_string(), "register@f1, 10.0.0.2:100, follower");
    assert_eq!(
        RegisterPeerTask::new("f1", NodeRole::Learner, "10.0.0.2", 100, 7).to_string(),
        "register@f1, 10.0.0.2:100, learner"
    );

    assert_eq!(UnregisterPeerTask::new("f1").to_string(), "unregister@f1");
    assert_eq!(
        HeartBeatPeerTask::new("f1", NodeRole::Follower, "10.0.0.2", 100, 9).to_string(),
        "heartbeat@f1, 9"
    );
    assert_eq!(
        SyncLogTask::new("f1", vec!["a".to_string(), "b".to_string()], false).to_string(),
        "log sync@f1, 2"
    );
    assert_eq!(
        ChangeRoleTask::new("f1", "admin").to_string(),
        "change role to admin"
    );
}

#[test]
fn peer_client_dispatches_queued_tasks_and_filters_self() {
    let (cluster, service, _sink) = service_pair();
    leader(&cluster, 100);
    service.register(&follower_request("follower0", 23818), 100);
    service.register(
        &RegisterRequest {
            node_type: NodeType::Learner,
            ..follower_request("learner0", 23819)
        },
        100,
    );

    let transport = Arc::new(InProcessPeerTransport::new(service).with_from_node_name("follower0"));
    transport.set_now_secs(101);
    let client = PeerClient::new("follower0", "127.0.0.1", 23817, transport)
        .with_retry_policy(0, Duration::ZERO);
    client.init().unwrap();
    assert!(client.server_connected());

    let register = Arc::new(RegisterPeerTask::new(
        "follower0",
        NodeRole::Follower,
        "127.0.0.2",
        23818,
        100,
    ));
    client.send_sync(register.clone()).unwrap();
    // follower0 already exists, so the service reports a duplicate.
    assert_eq!(register.response().error_code, error_code::DUPLICATE_NODE);
    assert_eq!(client.queued_count(), 0);
    assert_eq!(client.processed_count(), 1);

    let heartbeat = Arc::new(HeartBeatPeerTask::new(
        "follower0",
        NodeRole::Follower,
        "127.0.0.2",
        23818,
        130,
    ));
    client.send_sync(heartbeat.clone()).unwrap();
    let response = heartbeat.response();
    assert_eq!(response.error_code, 0);
    // The caller never sees itself in the leader-provided node list.
    assert!(response
        .other_nodes
        .iter()
        .all(|node| node.node_name() != "follower0"));
    assert_eq!(response.other_nodes.len(), 1);
}

#[test]
fn peer_client_retries_transport_errors_and_honours_terminate() {
    let (cluster, service, _sink) = service_pair();
    leader(&cluster, 100);
    service.register(&follower_request("follower0", 23818), 100);

    let transport = Arc::new(InProcessPeerTransport::new(service.clone()));
    transport.set_now_secs(101);
    transport.set_connected(false);
    let client = PeerClient::new("leader0", "127.0.0.1", 23817, transport.clone())
        .with_retry_policy(1, Duration::ZERO);
    // `reconnect` flips the in-process transport back on, so the retry succeeds.
    assert!(!client.server_connected());
    let heartbeat = Arc::new(HeartBeatPeerTask::new(
        "follower0",
        NodeRole::Follower,
        "127.0.0.2",
        23818,
        1,
    ));
    client.send_sync(heartbeat.clone()).unwrap();
    assert_eq!(heartbeat.response().error_code, 0);

    // Terminate is reserved for uninit and drains the queue.
    let pending = Arc::new(RegisterPeerTask::new(
        "follower0",
        NodeRole::Follower,
        "127.0.0.2",
        23818,
        1,
    ));
    client.send(pending.clone()).unwrap();
    client.uninit(true);
    assert!(!client.server_connected());
    assert_eq!(client.queued_count(), 0);
}

#[test]
fn task_error_mapping_uses_cpp_error_codes() {
    struct DeadTransport;
    impl PeerTransport for DeadTransport {
        fn register(&self, _: &RegisterRequest) -> Result<RegisterResponse, PeerError> {
            Err(PeerError::Transport("down".to_string()))
        }
        fn unregister(&self, _: &UnregisterRequest) -> Result<UnregisterResponse, PeerError> {
            Err(PeerError::Transport("down".to_string()))
        }
        fn heartbeat(&self, _: &HeartBeatRequest) -> Result<HeartBeatResponse, PeerError> {
            Err(PeerError::Transport("down".to_string()))
        }
        fn sync_log(&self, _: &SyncLogRequest) -> Result<SyncLogResponse, PeerError> {
            Err(PeerError::Transport("down".to_string()))
        }
        fn change_role(&self, _: &ChangeRoleRequest) -> Result<ChangeRoleResponse, PeerError> {
            Err(PeerError::Transport("down".to_string()))
        }
        fn new_leader(&self, _: &NewLeaderRequest) -> Result<NewLeaderResponse, PeerError> {
            Err(PeerError::Transport("down".to_string()))
        }
    }

    let transport = DeadTransport;
    let register = RegisterPeerTask::new("f", NodeRole::Follower, "ip", 1, 0);
    assert!(register.execute(&transport).is_err());
    assert_eq!(
        register.response().error_code,
        error_code::CANT_CONNECT_LEADER
    );

    let unregister = UnregisterPeerTask::new("f");
    assert!(unregister.execute(&transport).is_err());
    assert_eq!(
        unregister.response().error_code,
        error_code::CANT_CONNECT_LEADER
    );

    let heartbeat = HeartBeatPeerTask::new("f", NodeRole::Follower, "ip", 1, 0);
    assert!(heartbeat.execute(&transport).is_err());
    assert_eq!(
        heartbeat.response().error_code,
        error_code::CANT_CONNECT_LEADER
    );

    let sync = SyncLogTask::new("f", vec!["e".to_string()], true);
    assert!(sync.execute(&transport).is_err());
    assert_eq!(sync.response().error_code, error_code::CANT_CONNECT_SERVER);

    let role = ChangeRoleTask::new("f", "admin");
    assert!(role.execute(&transport).is_err());
    assert_eq!(role.response().error_code, error_code::CANT_CONNECT_SERVER);
}

#[test]
fn sync_log_applies_to_the_sink_and_records_progress() {
    let (cluster, service, sink) = service_pair();
    leader(&cluster, 100);

    let response = service.sync_log(&SyncLogRequest {
        node_name: "follower0".to_string(),
        log_entries: vec!["log-a".to_string(), "log-b".to_string()],
        on_startup: true,
    });
    assert_eq!(response.error_code, 0);
    assert_eq!(response.txn_timestamp, 2);
    assert_eq!(cluster.applied_log_count(), 2);
    let applied = sink.applied();
    assert_eq!(applied.len(), 1);
    assert_eq!(applied[0].0, "follower0");
    assert!(applied[0].2);

    let empty = service.sync_log(&SyncLogRequest {
        node_name: "follower0".to_string(),
        log_entries: Vec::new(),
        on_startup: false,
    });
    assert_eq!(empty.error_code, error_code::UNEXPECTED_ERROR);
    assert_eq!(cluster.applied_log_count(), 2);
}

#[test]
fn change_role_only_supports_admin() {
    let (cluster, service, _sink) = service_pair();
    leader(&cluster, 100);

    let rejected = service.change_role(&ChangeRoleRequest {
        node_name: "follower0".to_string(),
        node_type: NodeType::Follower,
    });
    assert_eq!(rejected.error_code, error_code::INVALID_NODE_ROLE);
    assert_eq!(cluster.role(), NodeRole::Leader);

    let changed = service.change_role(&ChangeRoleRequest {
        node_name: "leader0".to_string(),
        node_type: NodeType::Admin,
    });
    assert_eq!(changed.error_code, 0);
    assert_eq!(cluster.role(), NodeRole::Admin);
    assert_eq!(cluster.this_node().unwrap().node_role(), NodeRole::Admin);
}

#[test]
fn cluster_list_and_lookup_follow_node_role() {
    let cluster = ClusterManager::new();
    leader(&cluster, 100);
    for (index, port) in [23818, 23819].iter().enumerate() {
        let node = NodeInfo::new(
            NodeRole::Follower,
            NodeStatus::Alive,
            format!("f{index}"),
            "127.0.0.2",
            *port,
            0,
            100,
        );
        cluster.add_node_info(&node).unwrap();
    }
    let names: Vec<String> = cluster
        .list_nodes()
        .into_iter()
        .map(|node| node.node_name().to_string())
        .collect();
    assert_eq!(names, vec!["leader0", "f0", "f1"]);
    assert_eq!(
        cluster.get_node_info_by_name("f1").unwrap().node_port(),
        23819
    );
    assert_eq!(
        cluster.get_node_info_by_name("nope").unwrap_err().code(),
        error_code::NOT_EXIST_NODE
    );

    // Removing a node needs the leader role and an existing name.
    cluster
        .update_node_by_leader("f0", UpdateNodeOp::LostConnection)
        .unwrap();
    assert_eq!(
        cluster.get_node_info_by_name("f0").unwrap().node_status(),
        NodeStatus::LostConnection
    );
    cluster.remove_node_info("f0").unwrap();
    assert!(cluster.remove_node_info("f0").is_err());
    assert_eq!(cluster.node_count(), 1);
}

#[test]
fn pooled_server_round_robins_and_enforces_lifecycle() {
    let (cluster, service, _sink) = service_pair();
    leader(&cluster, 100);
    let server = PoolPeerThriftServer::new(service);
    server.set_now_secs(100);

    assert!(server.start().is_err(), "must be initialized first");
    assert!(server.init("127.0.0.1", 23817, 0).is_err());
    server.init("127.0.0.1", 23817, 2).unwrap();
    assert_eq!(server.address(), "127.0.0.1");
    assert_eq!(server.pool_size(), 2);

    server.start().unwrap();
    assert_eq!(server.status(), PeerThriftServerStatus::Running);
    assert!(server.start().is_err(), "already running");

    for index in 0..5 {
        let response = server
            .handle(PeerRequest::Register(RegisterRequest {
                node_name: format!("f{index}"),
                node_type: NodeType::Learner,
                ..follower_request("x", 23818 + index)
            }))
            .unwrap();
        match response {
            PeerResponse::Register(response) => assert_eq!(response.error_code, 0),
            other => panic!("unexpected response: {other:?}"),
        }
    }
    assert_eq!(server.worker_requests(), vec![3, 2]);

    server.shutdown().unwrap();
    assert_eq!(server.status(), PeerThriftServerStatus::Stopped);
    assert!(server
        .handle(PeerRequest::NewLeader(NewLeaderRequest::default()))
        .is_err());
    assert!(server.shutdown().is_ok(), "already stopped is a no-op");
    server.start().unwrap();
}

#[test]
fn peer_manager_dispatches_inbound_rpcs_and_records_history() {
    let manager = PeerManager::new("leader0", "127.0.0.1", 23817);
    manager.set_now_secs(100);
    assert_eq!(manager.local_node_name(), "leader0");
    assert_eq!(manager.node_state(), ("leader".into(), "alive".into()));
    assert!(manager.events().is_empty());

    // Requests are answered directly until the peer endpoint is started.
    assert_eq!(
        manager.peer_server().status(),
        PeerThriftServerStatus::Stopped
    );

    let registered = manager.handle_peer_request(PeerRequest::Register(RegisterRequest {
        node_name: "follower0".to_string(),
        node_type: NodeType::Follower,
        node_ip: "127.0.0.2".to_string(),
        node_port: 23818,
        txn_timestamp: 100,
    }));
    match registered {
        PeerResponse::Register(response) => assert_eq!(response.error_code, 0),
        other => panic!("unexpected response: {other:?}"),
    }
    assert_eq!(manager.peer_server().worker_requests(), Vec::<u64>::new());

    // Once started, the pooled endpoint round-robins the same requests.
    manager.start_peer_server("127.0.0.1", 23817, 2).unwrap();
    assert_eq!(
        manager.peer_server().status(),
        PeerThriftServerStatus::Running
    );

    manager.set_now_secs(101);
    let heartbeat = manager.handle_peer_request(PeerRequest::HeartBeat(heartbeat_request(
        "follower0",
        23818,
        120,
    )));
    match heartbeat {
        PeerResponse::HeartBeat(response) => {
            assert_eq!(response.error_code, 0);
            assert_eq!(response.sender_status, NodeStatus::Alive);
        }
        other => panic!("unexpected response: {other:?}"),
    }

    // Replicated log batches go out through `SyncLogTask`.
    let applied = manager
        .send_logs(
            "follower0",
            &["log-a".to_string(), "log-b".to_string()],
            true,
        )
        .unwrap();
    assert_eq!(applied, 2);
    assert_eq!(manager.cluster().applied_log_count(), 2);

    // A rejected request leaves the history untouched.
    let duplicate = manager.handle_peer_request(PeerRequest::Register(RegisterRequest {
        node_name: "follower0".to_string(),
        node_type: NodeType::Follower,
        node_ip: "127.0.0.2".to_string(),
        node_port: 23818,
        txn_timestamp: 100,
    }));
    match duplicate {
        PeerResponse::Register(response) => {
            assert_eq!(response.error_code, error_code::DUPLICATE_NODE);
        }
        other => panic!("unexpected response: {other:?}"),
    }
    assert_eq!(manager.events().len(), 2);
    assert_eq!(manager.peer_server().worker_requests(), vec![1, 1]);

    let removed = manager.handle_peer_request(PeerRequest::Unregister(UnregisterRequest {
        node_name: "follower0".to_string(),
    }));
    match removed {
        PeerResponse::Unregister(response) => assert_eq!(response.error_code, 0),
        other => panic!("unexpected response: {other:?}"),
    }

    let changed = manager.handle_peer_request(PeerRequest::ChangeRole(ChangeRoleRequest {
        node_name: "leader0".to_string(),
        node_type: NodeType::Admin,
    }));
    match changed {
        PeerResponse::ChangeRole(response) => assert_eq!(response.error_code, 0),
        other => panic!("unexpected response: {other:?}"),
    }
    assert_eq!(manager.node_state(), ("admin".into(), "alive".into()));
    // register, duplicate, unregister, change_role = 4 pooled requests.
    assert_eq!(manager.peer_server().worker_requests(), vec![2, 2]);

    assert_eq!(
        manager.events(),
        vec![
            "register@follower0, 127.0.0.2:23818, follower".to_string(),
            "heartbeat@follower0, 120".to_string(),
            "terminate@follower0".to_string(),
            "change-role@admin".to_string(),
        ]
    );
    assert_eq!(manager.list_nodes().len(), 1);

    // `shutdown` stops the peer endpoint, drains the queue and records the
    // local terminate.
    manager.shutdown();
    assert_eq!(
        manager.peer_server().status(),
        PeerThriftServerStatus::Stopped
    );
    assert_eq!(manager.events().last().unwrap(), "terminate@leader0");
}

#[test]
fn role_init_errors_are_reported() {
    let cluster = ClusterManager::new();
    leader(&cluster, 100);
    assert!(cluster
        .init_as_leader("other", "127.0.0.1", 1, 100)
        .is_err());
    assert!(cluster.check_heartbeat(100).is_ok());

    let reader = ClusterManager::new();
    reader
        .init_as_follower("f", "127.0.0.2", 1, "127.0.0.1", 2, 100)
        .unwrap();
    assert!(reader.check_heartbeat(100).is_err());
    assert!(reader.change_server_role(NodeRole::Learner, true).is_err());
}
