//! Geth tests

mod consistency;
mod runtime_oog;

use crate::utils::deploy_contract;
use alloy_primitives::{address, hex, map::HashMap, Address, Bytes, TxKind, B256, U256};
use alloy_rpc_types_eth::TransactionInfo;
use alloy_rpc_types_trace::geth::{
    erc7562::Erc7562Config, mux::MuxConfig, CallConfig, FlatCallConfig, GethDebugBuiltInTracerType,
    GethDebugTracerConfig, GethDebugTracerType, GethDebugTracingOptions, GethDefaultTracingOptions,
    GethTrace, PreStateConfig, PreStateFrame,
};
use revm::{
    bytecode::{opcode, Bytecode},
    context::TxEnv,
    context_interface::{result::ResultGas, ContextTr, TransactTo},
    database::CacheDB,
    database_interface::EmptyDB,
    handler::EvmTr,
    inspector::InspectorEvmTr,
    primitives::{eip7708::ETH_TRANSFER_LOG_ADDRESS, hardfork::SpecId},
    state::AccountInfo,
    Context, InspectEvm, MainBuilder, MainContext,
};
use revm_inspectors::tracing::{
    DebugInspector, MuxInspector, TracingInspector, TracingInspectorConfig,
};

/// Exercise the RPC options through dispatch, execution, and result serialization.
#[test]
fn test_debug_empty_tracer() {
    fn trace(options: serde_json::Value) -> serde_json::Value {
        let opts: GethDebugTracingOptions = serde_json::from_value(options).unwrap();
        let expected_config = opts.config;
        let mut inspector = DebugInspector::new(opts).unwrap();
        let DebugInspector::Default(inner, config) = &inspector else {
            panic!("expected the default opcode logger");
        };
        assert_eq!(*config, expected_config);
        assert_eq!(*inner.config(), TracingInspectorConfig::from_geth_config(&expected_config));

        // Write memory and storage, and call the identity precompile to populate return data.
        let code = hex!("602a6000526020600060206000600461fffffa50602a60005560206000f3");
        let account = address!("1000000000000000000000000000000000000001");
        let context =
            Context::mainnet().with_db(CacheDB::<EmptyDB>::default()).modify_db_chained(|db| {
                db.insert_account_info(
                    account,
                    AccountInfo {
                        code: Some(Bytecode::new_raw(code.into())),
                        ..Default::default()
                    },
                );
            });
        let mut evm = context.build_mainnet().with_inspector(&mut inspector);
        let res = evm
            .inspect_tx(TxEnv {
                gas_limit: 100000,
                kind: TransactTo::Call(account),
                ..Default::default()
            })
            .unwrap();
        assert!(res.result.is_success());
        let (ctx, inspector) = evm.ctx_inspector();
        let tx = ctx.tx().clone();
        let block = ctx.block().clone();
        let result = inspector.get_result(None, &tx, &block, &res, ctx.db_mut()).unwrap();
        assert!(matches!(result, GethTrace::Default(_)));
        let result = serde_json::to_value(result).unwrap();
        let logs = result["structLogs"].as_array().unwrap();
        assert!(!logs.is_empty());
        for (field, enabled) in [
            ("memory", expected_config.enable_memory.unwrap_or_default()),
            ("stack", !expected_config.disable_stack.unwrap_or_default()),
            ("storage", !expected_config.disable_storage.unwrap_or_default()),
            ("returnData", expected_config.enable_return_data.unwrap_or_default()),
        ] {
            let populated = logs.iter().any(|log| match log.get(field) {
                Some(serde_json::Value::Array(value)) => !value.is_empty(),
                Some(serde_json::Value::Object(value)) => !value.is_empty(),
                Some(serde_json::Value::String(value)) => !value.is_empty() && value != "0x",
                _ => false,
            });
            assert_eq!(populated, enabled, "{field}");
            if !enabled {
                assert!(logs.iter().all(|log| log.get(field).is_none()), "{field}");
            }
        }
        result
    }

    let mut configs = vec![serde_json::json!({})];
    for flags in 0..16 {
        configs.push(serde_json::json!({
            "enableMemory": flags & 1 != 0,
            "disableStack": flags & 2 != 0,
            "disableStorage": flags & 4 != 0,
            "enableReturnData": flags & 8 != 0,
        }));
    }
    for mut options in configs {
        let absent = trace(options.clone());
        options["tracer"] = serde_json::json!("");
        assert_eq!(trace(options.clone()), absent, "options: {options}");
    }
}

/// The default tracer moves the recorded stacks into the struct logs, matching the copied ones.
#[test]
fn test_debug_default_tracer_moves_stacks() {
    let caller = address!("1000000000000000000000000000000000000001");
    let callee = address!("1000000000000000000000000000000000000002");
    // Call the callee with zero arguments, then push a value.
    let mut caller_code = hex!("6000600060006000600073").to_vec();
    caller_code.extend_from_slice(callee.as_slice());
    caller_code.extend_from_slice(&hex!("5af150600700"));
    let context =
        Context::mainnet().with_db(CacheDB::<EmptyDB>::default()).modify_db_chained(|db| {
            for (address, code) in [(caller, caller_code), (callee, hex!("6001600201").to_vec())] {
                db.insert_account_info(
                    address,
                    AccountInfo {
                        code: Some(Bytecode::new_raw(code.into())),
                        ..Default::default()
                    },
                );
            }
        });
    let mut inspector = DebugInspector::new(Default::default()).unwrap();
    let mut evm = context.build_mainnet().with_inspector(&mut inspector);
    let res = evm
        .inspect_tx(TxEnv {
            gas_limit: 100000,
            kind: TransactTo::Call(caller),
            ..Default::default()
        })
        .unwrap();
    assert!(res.result.is_success());

    let (ctx, inspector) = evm.ctx_inspector();
    let DebugInspector::Default(tracer, config) = &*inspector else {
        panic!("expected the default opcode logger");
    };
    let expected = tracer.geth_builder().geth_traces_with_result_gas(
        *res.result.gas(),
        res.result.output().unwrap_or_default().clone(),
        *config,
    );
    assert!(expected.struct_logs.iter().any(|log| log.depth == 2));
    assert!(expected.struct_logs.iter().all(|log| log.stack.is_some()));

    let tx = ctx.tx().clone();
    let block = ctx.block().clone();
    let result = inspector.get_result(None, &tx, &block, &res, ctx.db_mut()).unwrap();
    assert_eq!(result, GethTrace::Default(expected));
}

#[test]
fn test_debug_nonempty_tracer() {
    let opts = serde_json::from_value(serde_json::json!({"tracer": "callTracer"})).unwrap();
    assert!(matches!(DebugInspector::new(opts).unwrap(), DebugInspector::CallTracer(..)));

    let code = "{step: function() {}, fault: function() {}, result: function() {return {};}}";
    for code in [code, " ", "\t\n"] {
        let opts = serde_json::from_value(serde_json::json!({"tracer": code})).unwrap();
        let result = DebugInspector::new(opts);
        #[cfg(not(feature = "js-tracer"))]
        assert!(matches!(
            result,
            Err(revm_inspectors::tracing::DebugInspectorError::JsTracerNotEnabled)
        ));
        #[cfg(feature = "js-tracer")]
        if code.trim().is_empty() {
            assert!(matches!(
                result,
                Err(revm_inspectors::tracing::DebugInspectorError::JsInspector(_))
            ));
        } else {
            assert!(matches!(result.unwrap(), DebugInspector::Js(_)));
        }
    }
}

#[test]
fn test_geth_calltracer_logs() {
    /*
    contract LogTracing {
        event Log(address indexed addr, uint256 value);

        fallback() external payable {
            emit Log(msg.sender, msg.value);

            try this.nestedEmitWithFailure() {} catch {}
            try this.nestedEmitWithFailureAfterNestedEmit() {} catch {}
            this.nestedEmitWithSuccess();
        }

        function nestedEmitWithFailure() external {
            emit Log(msg.sender, 0);
            require(false, "nestedEmitWithFailure");
        }

        function nestedEmitWithFailureAfterNestedEmit() external {
            this.doubleNestedEmitWithSuccess();
            require(false, "nestedEmitWithFailureAfterNestedEmit");
        }

        function doubleNestedEmitWithSuccess() external {
            emit Log(msg.sender, 0);
            this.nestedEmitWithSuccess();
        }

        function nestedEmitWithSuccess() external {
            emit Log(msg.sender, 0);
        }
    }
    */
    let mut evm = Context::mainnet().with_db(CacheDB::new(EmptyDB::default())).build_mainnet();
    let code = hex!("608060405234801561001057600080fd5b506103ac806100206000396000f3fe60806040526004361061003f5760003560e01c80630332ed131461014d5780636ae1ad40146101625780638384a00214610177578063de7eb4f31461018c575b60405134815233906000805160206103578339815191529060200160405180910390a2306001600160a01b0316636ae1ad406040518163ffffffff1660e01b8152600401600060405180830381600087803b15801561009d57600080fd5b505af19250505080156100ae575060015b50306001600160a01b0316630332ed136040518163ffffffff1660e01b8152600401600060405180830381600087803b1580156100ea57600080fd5b505af19250505080156100fb575060015b50306001600160a01b0316638384a0026040518163ffffffff1660e01b8152600401600060405180830381600087803b15801561013757600080fd5b505af115801561014b573d6000803e3d6000fd5b005b34801561015957600080fd5b5061014b6101a1565b34801561016e57600080fd5b5061014b610253565b34801561018357600080fd5b5061014b6102b7565b34801561019857600080fd5b5061014b6102dd565b306001600160a01b031663de7eb4f36040518163ffffffff1660e01b8152600401600060405180830381600087803b1580156101dc57600080fd5b505af11580156101f0573d6000803e3d6000fd5b505060405162461bcd60e51b8152602060048201526024808201527f6e6573746564456d6974576974684661696c75726541667465724e6573746564604482015263115b5a5d60e21b6064820152608401915061024a9050565b60405180910390fd5b6040516000815233906000805160206103578339815191529060200160405180910390a260405162461bcd60e51b81526020600482015260156024820152746e6573746564456d6974576974684661696c75726560581b604482015260640161024a565b6040516000815233906000805160206103578339815191529060200160405180910390a2565b6040516000815233906000805160206103578339815191529060200160405180910390a2306001600160a01b0316638384a0026040518163ffffffff1660e01b8152600401600060405180830381600087803b15801561033c57600080fd5b505af1158015610350573d6000803e3d6000fd5b5050505056fef950957d2407bed19dc99b718b46b4ce6090c05589006dfb86fd22c34865b23ea2646970667358221220090a696b9fbd22c7d1cc2a0b6d4a48c32d3ba892480713689a3145b73cfeb02164736f6c63430008130033");
    let deployer = Address::ZERO;
    let addr =
        deploy_contract(&mut evm, code.into(), deployer, SpecId::LONDON).created_address().unwrap();

    let mut insp =
        TracingInspector::new(TracingInspectorConfig::default_geth().set_record_logs(true));

    let mut evm = evm.with_inspector(&mut insp);

    let res = evm
        .inspect_tx(TxEnv {
            caller: deployer,
            gas_limit: 1000000,
            kind: TransactTo::Call(addr),
            data: Bytes::default(), // call fallback
            nonce: 1,
            ..Default::default()
        })
        .unwrap();
    assert!(res.result.is_success());

    let call_frame = insp
        .with_transaction_gas_used(res.result.tx_gas_used())
        .geth_builder()
        .geth_call_traces(CallConfig::default().with_log(), res.result.tx_gas_used());

    // top-level call succeeded, no log and three subcalls
    assert_eq!(call_frame.calls.len(), 3);
    assert_eq!(call_frame.logs.len(), 1);
    assert!(call_frame.error.is_none());

    // first subcall failed, and no logs
    assert!(call_frame.calls[0].logs.is_empty());
    assert!(call_frame.calls[0].error.is_some());

    // second subcall failed, with a two nested subcalls that emitted logs, but none should be
    // included
    assert_eq!(call_frame.calls[1].calls.len(), 1);
    assert!(call_frame.calls[1].logs.is_empty());
    assert!(call_frame.calls[1].error.is_some());
    assert!(call_frame.calls[1].calls[0].logs.is_empty());
    assert!(call_frame.calls[1].calls[0].error.is_none());
    assert!(call_frame.calls[1].calls[0].calls[0].logs.is_empty());
    assert!(call_frame.calls[1].calls[0].calls[0].error.is_none());

    // third subcall succeeded, one log
    assert_eq!(call_frame.calls[2].logs.len(), 1);
    assert!(call_frame.calls[2].error.is_none());
}

#[test]
fn test_geth_erc7562_tracer() {
    let code = hex!("6001600052602060002060005500");
    let account = address!("1000000000000000000000000000000000000001");
    let caller = address!("1000000000000000000000000000000000000002");

    let context =
        Context::mainnet().with_db(CacheDB::<EmptyDB>::default()).modify_db_chained(|db| {
            db.insert_account_info(
                account,
                AccountInfo { code: Some(Bytecode::new_raw(code.into())), ..Default::default() },
            );
        });

    let opts = GethDebugTracingOptions::erc7562_tracer(Erc7562Config::default());
    let mut inspector = DebugInspector::new(opts).unwrap();
    let mut evm = context.build_mainnet().with_inspector(&mut inspector);

    let res = evm
        .inspect_tx(TxEnv {
            caller,
            gas_limit: 1000000,
            kind: TransactTo::Call(account),
            data: Bytes::default(),
            nonce: 0,
            ..Default::default()
        })
        .unwrap();
    assert!(res.result.is_success(), "{res:#?}");

    let (ctx, inspector) = evm.ctx_inspector();
    let tx_env = ctx.tx().clone();
    let block_env = ctx.block().clone();
    let trace = inspector.get_result(None, &tx_env, &block_env, &res, ctx.db_mut()).unwrap();

    match trace {
        GethTrace::Erc7562Tracer(frame) => {
            assert!(frame.used_opcodes.contains_key(&opcode::KECCAK256));
            assert!(frame.used_opcodes.contains_key(&opcode::SSTORE));
            assert!(frame.accessed_slots.writes.contains_key(&B256::ZERO));
            assert!(!frame.keccak.is_empty());
        }
        _ => panic!("Expected Erc7562Tracer"),
    }
}

fn trace_contract(
    spec: SpecId,
    opts: GethDebugTracingOptions,
    code: Bytes,
) -> (GethTrace, ResultGas) {
    let contract = address!("1000000000000000000000000000000000000001");
    let caller = address!("1000000000000000000000000000000000000002");
    let context = Context::mainnet()
        .with_db(CacheDB::<EmptyDB>::default())
        .modify_cfg_chained(|cfg| cfg.set_spec_and_mainnet_gas_params(spec))
        .modify_db_chained(|db| {
            db.insert_account_info(
                contract,
                AccountInfo { code: Some(Bytecode::new_raw(code)), ..Default::default() },
            );
        });
    let mut inspector = DebugInspector::new(opts).unwrap();
    let mut evm = context.build_mainnet().with_inspector(&mut inspector);

    let res = evm
        .inspect_tx(TxEnv {
            caller,
            gas_limit: 1_000_000,
            gas_price: 0,
            kind: TransactTo::Call(contract),
            data: Bytes::default(),
            nonce: 0,
            ..Default::default()
        })
        .unwrap();
    assert!(res.result.is_success(), "{res:#?}");

    let (ctx, inspector) = evm.ctx_inspector();
    let tx_env = ctx.tx().clone();
    let block_env = ctx.block().clone();
    let trace = inspector.get_result(None, &tx_env, &block_env, &res, ctx.db_mut()).unwrap();
    (trace, *res.result.gas())
}

#[test]
fn test_geth_state_gas_tracer() {
    // SSTORE slot 0 from zero to one, then STOP.
    let code = hex!("600160005500").into();
    let (trace, gas) =
        trace_contract(SpecId::AMSTERDAM, GethDebugTracingOptions::state_gas_tracer(), code);
    assert!(gas.block_state_gas_used() > 0);

    match trace {
        GethTrace::StateGasTracer(frame) => {
            assert_eq!(frame.gas_used, gas.tx_gas_used());
            assert_eq!(frame.execution_gas_used, gas.block_regular_gas_used());
            assert_eq!(frame.state_gas_used, gas.block_state_gas_used());
            assert_eq!(frame.gas_refund, gas.final_refunded());
        }
        _ => panic!("Expected StateGasTracer"),
    }
}

#[test]
fn test_geth_eip8037_fields_follow_fork() {
    // SSTORE slot 0 from zero to one and restore it to zero. This exercises both positive and
    // negative per-opcode state-gas changes while leaving the transaction's final state gas at
    // zero.
    let code = hex!("6001600055600060005500");

    for (spec, enabled) in [(SpecId::OSAKA, false), (SpecId::AMSTERDAM, true)] {
        let (trace, gas) = trace_contract(spec, GethDebugTracingOptions::default(), code.into());
        assert_eq!(gas.block_state_gas_used(), 0);

        let GethTrace::Default(frame) = trace else {
            panic!("Expected default tracer");
        };
        assert_eq!(frame.execution_gas_used, enabled.then_some(gas.block_regular_gas_used()));
        assert_eq!(frame.state_gas_used, enabled.then_some(0));
        assert_eq!(frame.gas_refund, enabled.then_some(gas.final_refunded()));

        let sstores =
            frame.struct_logs.iter().filter(|log| log.opcode() == "SSTORE").collect::<Vec<_>>();
        assert_eq!(sstores.len(), 2);
        if enabled {
            assert!(sstores[0].state_gas_cost.is_some_and(|cost| cost > 0), "{sstores:#?}");
            assert!(sstores[1].state_gas_cost.is_some_and(|cost| cost < 0), "{sstores:#?}");
            assert!(frame.struct_logs.iter().all(|log| log.state_gas_reservoir.is_some()));
        } else {
            assert!(frame
                .struct_logs
                .iter()
                .all(|log| { log.state_gas_cost.is_none() && log.state_gas_reservoir.is_none() }));
        }

        let value = serde_json::to_value(&frame).unwrap();
        assert_eq!(value.get("executionGasUsed").is_some(), enabled);
        assert_eq!(value.get("stateGasUsed").is_some(), enabled);
        assert_eq!(value.get("gasRefund").is_some(), enabled);
        if enabled {
            let sstore_logs = value["structLogs"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|log| log["op"] == "SSTORE")
                .collect::<Vec<_>>();
            assert!(sstore_logs[0]["stateGasCost"].as_i64().is_some_and(|cost| cost > 0));
            assert!(sstore_logs[1]["stateGasCost"].as_i64().is_some_and(|cost| cost < 0));
        }

        let (trace, call_gas) = trace_contract(
            spec,
            GethDebugTracingOptions::call_tracer(CallConfig::default()),
            code.into(),
        );
        let GethTrace::CallTracer(frame) = trace else {
            panic!("Expected call tracer");
        };
        assert_eq!(
            frame.execution_gas_used,
            enabled.then(|| U256::from(call_gas.block_regular_gas_used()))
        );
        assert_eq!(frame.state_gas_used, enabled.then_some(U256::ZERO));
        assert_eq!(frame.gas_refund, enabled.then(|| U256::from(call_gas.final_refunded())));

        // Empty-code calls do not initialize an interpreter, so the fork must also be captured at
        // frame entry.
        let (trace, empty_gas) =
            trace_contract(spec, GethDebugTracingOptions::default(), Bytes::new());
        let GethTrace::Default(frame) = trace else {
            panic!("Expected default tracer");
        };
        assert_eq!(frame.execution_gas_used, enabled.then_some(empty_gas.block_regular_gas_used()));
        assert_eq!(frame.state_gas_used, enabled.then_some(0));
        assert_eq!(frame.gas_refund, enabled.then_some(empty_gas.final_refunded()));
    }
}

#[test]
fn test_geth_mux_tracer() {
    /*
    contract LogTracing {
        event Log(address indexed addr, uint256 value);

        fallback() external payable {
            emit Log(msg.sender, msg.value);

            try this.nestedEmitWithFailure() {} catch {}
            try this.nestedEmitWithFailureAfterNestedEmit() {} catch {}
            this.nestedEmitWithSuccess();
        }

        function nestedEmitWithFailure() external {
            emit Log(msg.sender, 0);
            require(false, "nestedEmitWithFailure");
        }

        function nestedEmitWithFailureAfterNestedEmit() external {
            this.doubleNestedEmitWithSuccess();
            require(false, "nestedEmitWithFailureAfterNestedEmit");
        }

        function doubleNestedEmitWithSuccess() external {
            emit Log(msg.sender, 0);
            this.nestedEmitWithSuccess();
        }

        function nestedEmitWithSuccess() external {
            emit Log(msg.sender, 0);
        }

        function nestedRevert() external {
            this.nestedEmitWithFailure();
        }
    }
    */

    let mut evm = Context::mainnet().with_db(CacheDB::new(EmptyDB::default())).build_mainnet();

    let code = hex!("608060405234801561001057600080fd5b506103ac806100206000396000f3fe60806040526004361061003f5760003560e01c80630332ed131461014d5780636ae1ad40146101625780638384a00214610177578063de7eb4f31461018c575b60405134815233906000805160206103578339815191529060200160405180910390a2306001600160a01b0316636ae1ad406040518163ffffffff1660e01b8152600401600060405180830381600087803b15801561009d57600080fd5b505af19250505080156100ae575060015b50306001600160a01b0316630332ed136040518163ffffffff1660e01b8152600401600060405180830381600087803b1580156100ea57600080fd5b505af19250505080156100fb575060015b50306001600160a01b0316638384a0026040518163ffffffff1660e01b8152600401600060405180830381600087803b15801561013757600080fd5b505af115801561014b573d6000803e3d6000fd5b005b34801561015957600080fd5b5061014b6101a1565b34801561016e57600080fd5b5061014b610253565b34801561018357600080fd5b5061014b6102b7565b34801561019857600080fd5b5061014b6102dd565b306001600160a01b031663de7eb4f36040518163ffffffff1660e01b8152600401600060405180830381600087803b1580156101dc57600080fd5b505af11580156101f0573d6000803e3d6000fd5b505060405162461bcd60e51b8152602060048201526024808201527f6e6573746564456d6974576974684661696c75726541667465724e6573746564604482015263115b5a5d60e21b6064820152608401915061024a9050565b60405180910390fd5b6040516000815233906000805160206103578339815191529060200160405180910390a260405162461bcd60e51b81526020600482015260156024820152746e6573746564456d6974576974684661696c75726560581b604482015260640161024a565b6040516000815233906000805160206103578339815191529060200160405180910390a2565b6040516000815233906000805160206103578339815191529060200160405180910390a2306001600160a01b0316638384a0026040518163ffffffff1660e01b8152600401600060405180830381600087803b15801561033c57600080fd5b505af1158015610350573d6000803e3d6000fd5b5050505056fef950957d2407bed19dc99b718b46b4ce6090c05589006dfb86fd22c34865b23ea2646970667358221220090a696b9fbd22c7d1cc2a0b6d4a48c32d3ba892480713689a3145b73cfeb02164736f6c63430008130033");
    let deployer = Address::ZERO;
    let addr =
        deploy_contract(&mut evm, code.into(), deployer, SpecId::LONDON).created_address().unwrap();

    let call_config = CallConfig { only_top_call: Some(false), with_log: Some(true) };
    let flatcall_config =
        FlatCallConfig { convert_parity_errors: Some(true), include_precompiles: None };
    let prestate_config = PreStateConfig { diff_mode: Some(false), ..Default::default() };

    let config = MuxConfig(HashMap::from_iter([
        (GethDebugTracerType::BuiltInTracer(GethDebugBuiltInTracerType::FourByteTracer), None),
        (
            GethDebugTracerType::BuiltInTracer(GethDebugBuiltInTracerType::CallTracer),
            Some(GethDebugTracerConfig(serde_json::to_value(call_config).unwrap())),
        ),
        (
            GethDebugTracerType::BuiltInTracer(GethDebugBuiltInTracerType::PreStateTracer),
            Some(GethDebugTracerConfig(serde_json::to_value(prestate_config).unwrap())),
        ),
        (
            GethDebugTracerType::BuiltInTracer(GethDebugBuiltInTracerType::FlatCallTracer),
            Some(GethDebugTracerConfig(serde_json::to_value(flatcall_config).unwrap())),
        ),
        (GethDebugTracerType::BuiltInTracer(GethDebugBuiltInTracerType::StateGasTracer), None),
    ]));

    let mut insp = MuxInspector::try_from_config(config.clone()).unwrap();

    let mut evm = evm.with_inspector(&mut insp);

    let res = evm
        .inspect_tx(TxEnv {
            caller: deployer,
            gas_limit: 1000000,
            kind: TransactTo::Call(addr),
            data: Bytes::default(), // call fallback
            nonce: 1,
            ..Default::default()
        })
        .unwrap();
    assert!(res.result.is_success());

    let (ctx, inspector) = evm.ctx_inspector();
    let frame =
        inspector.try_into_mux_frame(&res, ctx.db_ref(), TransactionInfo::default()).unwrap();

    assert_eq!(frame.0.len(), 5);
    assert!(frame.0.contains_key(&GethDebugTracerType::BuiltInTracer(
        GethDebugBuiltInTracerType::FourByteTracer
    )));
    assert!(frame
        .0
        .contains_key(&GethDebugTracerType::BuiltInTracer(GethDebugBuiltInTracerType::CallTracer)));
    assert!(frame.0.contains_key(&GethDebugTracerType::BuiltInTracer(
        GethDebugBuiltInTracerType::PreStateTracer
    )));
    assert!(frame.0.contains_key(&GethDebugTracerType::BuiltInTracer(
        GethDebugBuiltInTracerType::FlatCallTracer
    )));
    assert!(frame.0.contains_key(&GethDebugTracerType::BuiltInTracer(
        GethDebugBuiltInTracerType::StateGasTracer
    )));

    let four_byte_frame = frame.0
        [&GethDebugTracerType::BuiltInTracer(GethDebugBuiltInTracerType::FourByteTracer)]
        .clone();
    match four_byte_frame {
        GethTrace::FourByteTracer(four_byte_frame) => {
            assert_eq!(four_byte_frame.0.len(), 4);
            assert!(four_byte_frame.0.contains_key("0x0332ed13-0"));
            assert!(four_byte_frame.0.contains_key("0x6ae1ad40-0"));
            assert!(four_byte_frame.0.contains_key("0x8384a002-0"));
            assert!(four_byte_frame.0.contains_key("0xde7eb4f3-0"));
        }
        _ => panic!("Expected FourByteTracer"),
    }

    let call_frame = frame.0
        [&GethDebugTracerType::BuiltInTracer(GethDebugBuiltInTracerType::CallTracer)]
        .clone();
    match call_frame {
        GethTrace::CallTracer(call_frame) => {
            assert_eq!(call_frame.calls.len(), 3);
            assert_eq!(call_frame.logs.len(), 1);
        }
        _ => panic!("Expected CallTracer"),
    }

    let prestate_frame = frame.0
        [&GethDebugTracerType::BuiltInTracer(GethDebugBuiltInTracerType::PreStateTracer)]
        .clone();
    match prestate_frame {
        GethTrace::PreStateTracer(prestate_frame) => {
            if let PreStateFrame::Default(prestate_mode) = prestate_frame {
                assert_eq!(prestate_mode.0.len(), 2);
            } else {
                panic!("Expected Default PreStateFrame");
            }
        }
        _ => panic!("Expected PreStateTracer"),
    }

    let flatcall_frame = frame.0
        [&GethDebugTracerType::BuiltInTracer(GethDebugBuiltInTracerType::FlatCallTracer)]
        .clone();
    match flatcall_frame {
        GethTrace::FlatCallTracer(traces) => {
            assert_eq!(traces.len(), 6);
            assert!(traces[0].trace.error.is_none());
            assert!(traces[1].trace.error.is_some());
            assert!(traces[2].trace.error.is_some());
            assert!(traces[3].trace.error.is_none());
            assert!(traces[4].trace.error.is_none());
            assert!(traces[5].trace.error.is_none());
        }
        _ => panic!("Expected FlatCallTracer"),
    }

    let state_gas_frame = frame.0
        [&GethDebugTracerType::BuiltInTracer(GethDebugBuiltInTracerType::StateGasTracer)]
        .clone();
    match state_gas_frame {
        GethTrace::StateGasTracer(state_gas) => {
            assert_eq!(state_gas.gas_used, res.result.gas().tx_gas_used());
            assert_eq!(state_gas.execution_gas_used, res.result.gas().block_regular_gas_used());
            assert_eq!(state_gas.state_gas_used, res.result.gas().block_state_gas_used());
            assert_eq!(state_gas.gas_refund, res.result.gas().final_refunded());
        }
        _ => panic!("Expected StateGasTracer"),
    }
}

#[test]
fn test_geth_inspector_reset() {
    let insp = TracingInspector::new(TracingInspectorConfig::default_geth());

    let context = Context::mainnet()
        .with_db(CacheDB::new(EmptyDB::default()))
        .modify_cfg_chained(|cfg| cfg.spec = SpecId::LONDON);

    assert_eq!(insp.traces().nodes().first().unwrap().trace.gas_limit, 0);

    let mut evm = context.build_mainnet_with_inspector(insp);
    let tx = TxEnv::builder()
        .caller(Address::ZERO)
        .gas_limit(1000000)
        .gas_price(Default::default())
        .kind(TxKind::Call(Address::ZERO))
        .build_fill();
    // first run inspector
    let res = evm.inspect_tx(tx.clone()).unwrap();
    assert!(res.result.is_success());
    assert_eq!(
        evm.inspector()
            .clone()
            .with_transaction_gas_limit(evm.ctx().tx().gas_limit)
            .traces()
            .nodes()
            .first()
            .unwrap()
            .trace
            .gas_limit,
        1000000
    );

    // reset the inspector
    evm.inspector().fuse();
    assert_eq!(evm.inspector().traces().nodes().first().unwrap().trace.gas_limit, 0);

    // second run inspector after reset
    let res = evm.inspect_tx(tx).unwrap();
    assert!(res.result.is_success());
    let gas_limit = evm.ctx().tx().gas_limit;
    assert_eq!(
        evm.into_inspector()
            .with_transaction_gas_limit(gas_limit)
            .traces()
            .nodes()
            .first()
            .unwrap()
            .trace
            .gas_limit,
        1000000
    );
}

#[test]
fn test_geth_calltracer_top_call_reverting() {
    /*
    Test that verifies the behavior of only_top_call with a reverting transaction.
    Uses the LogTracing contract which has functions that make nested calls and revert.
    */
    let mut evm = Context::mainnet().with_db(CacheDB::new(EmptyDB::default())).build_mainnet();

    // Use the LogTracing contract from test_geth_calltracer_logs
    let code = hex!("0x608060405234801561001057600080fd5b50610694806100206000396000f3fe60806040526004361061004e5760003560e01c80630332ed13146101af5780636ae1ad40146101c65780638384a002146101dd578063c8cc8494146101f4578063de7eb4f31461020b5761004f565b5b3373ffffffffffffffffffffffffffffffffffffffff167ff950957d2407bed19dc99b718b46b4ce6090c05589006dfb86fd22c34865b23e3460405161009591906104d4565b60405180910390a23073ffffffffffffffffffffffffffffffffffffffff16636ae1ad406040518163ffffffff1660e01b8152600401600060405180830381600087803b1580156100e557600080fd5b505af19250505080156100f6575060015b503073ffffffffffffffffffffffffffffffffffffffff16630332ed136040518163ffffffff1660e01b8152600401600060405180830381600087803b15801561013f57600080fd5b505af1925050508015610150575060015b503073ffffffffffffffffffffffffffffffffffffffff16638384a0026040518163ffffffff1660e01b8152600401600060405180830381600087803b15801561019957600080fd5b505af11580156101ad573d6000803e3d6000fd5b005b3480156101bb57600080fd5b506101c4610222565b005b3480156101d257600080fd5b506101db6102c5565b005b3480156101e957600080fd5b506101f2610357565b005b34801561020057600080fd5b506102096103a8565b005b34801561021757600080fd5b5061022061040a565b005b3073ffffffffffffffffffffffffffffffffffffffff1663de7eb4f36040518163ffffffff1660e01b8152600401600060405180830381600087803b15801561026a57600080fd5b505af115801561027e573d6000803e3d6000fd5b5050505060006102c3576040517f08c379a00000000000000000000000000000000000000000000000000000000081526004016102ba90610572565b60405180910390fd5b565b3373ffffffffffffffffffffffffffffffffffffffff167ff950957d2407bed19dc99b718b46b4ce6090c05589006dfb86fd22c34865b23e600060405161030c91906105d7565b60405180910390a26000610355576040517f08c379a000000000000000000000000000000000000000000000000000000000815260040161034c9061063e565b60405180910390fd5b565b3373ffffffffffffffffffffffffffffffffffffffff167ff950957d2407bed19dc99b718b46b4ce6090c05589006dfb86fd22c34865b23e600060405161039e91906105d7565b60405180910390a2565b3073ffffffffffffffffffffffffffffffffffffffff16636ae1ad406040518163ffffffff1660e01b8152600401600060405180830381600087803b1580156103f057600080fd5b505af1158015610404573d6000803e3d6000fd5b50505050565b3373ffffffffffffffffffffffffffffffffffffffff167ff950957d2407bed19dc99b718b46b4ce6090c05589006dfb86fd22c34865b23e600060405161045191906105d7565b60405180910390a23073ffffffffffffffffffffffffffffffffffffffff16638384a0026040518163ffffffff1660e01b8152600401600060405180830381600087803b1580156104a157600080fd5b505af11580156104b5573d6000803e3d6000fd5b50505050565b6000819050919050565b6104ce816104bb565b82525050565b60006020820190506104e960008301846104c5565b92915050565b600082825260208201905092915050565b7f6e6573746564456d6974576974684661696c75726541667465724e657374656460008201527f456d697400000000000000000000000000000000000000000000000000000000602082015250565b600061055c6024836104ef565b915061056782610500565b604082019050919050565b6000602082019050818103600083015261058b8161054f565b9050919050565b6000819050919050565b6000819050919050565b60006105c16105bc6105b784610592565b61059c565b6104bb565b9050919050565b6105d1816105a6565b82525050565b60006020820190506105ec60008301846105c8565b92915050565b7f6e6573746564456d6974576974684661696c7572650000000000000000000000600082015250565b60006106286015836104ef565b9150610633826105f2565b602082019050919050565b600060208201905081810360008301526106578161061b565b905091905056fea264697066735822122071d074b2a07496c0c9168e0a9fa623892624715f6fb50195649cbea96e486eed64736f6c634300080d0033");
    let deployer = Address::ZERO;
    let addr =
        deploy_contract(&mut evm, code.into(), deployer, SpecId::LONDON).created_address().unwrap();

    // Test with only_top_call = true on a transaction that has nested calls and reverts
    let mut insp = TracingInspector::new(TracingInspectorConfig::default_geth());
    let mut evm = evm.with_inspector(&mut insp);

    // Call nestedEmitWithFailureAfterNestedEmit which has nested calls before reverting
    let res = evm
        .inspect_tx(TxEnv {
            caller: deployer,
            gas_limit: 1000000,
            kind: TransactTo::Call(addr),
            data: hex!("0332ed13").into(), // nestedEmitWithFailureAfterNestedEmit() selector
            nonce: 1,
            ..Default::default()
        })
        .unwrap();

    assert!(!res.result.is_success());

    // Get call traces with only_top_call = true
    let call_config_top = CallConfig { only_top_call: Some(true), with_log: Some(false) };
    let call_frame_top = insp
        .with_transaction_gas_used(res.result.tx_gas_used())
        .geth_builder()
        .geth_call_traces(call_config_top, res.result.tx_gas_used());

    // With only_top_call = true, we should not see any subcalls in the trace
    assert_eq!(call_frame_top.calls.len(), 0, "Should have no subcalls when only_top_call is true");
    assert!(call_frame_top.error.is_some(), "Top call should have an error");

    // Now test with only_top_call = false to verify we see the nested structure
    let mut insp2 = TracingInspector::new(TracingInspectorConfig::default_geth());
    let mut evm2 = Context::mainnet().with_db(CacheDB::new(EmptyDB::default())).build_mainnet();

    let addr2 = deploy_contract(&mut evm2, code.into(), deployer, SpecId::LONDON)
        .created_address()
        .unwrap();
    let mut evm2 = evm2.with_inspector(&mut insp2);

    let res2 = evm2
        .inspect_tx(TxEnv {
            caller: deployer,
            gas_limit: 1000000,
            kind: TransactTo::Call(addr2),
            data: hex!("0332ed13").into(), // nestedEmitWithFailureAfterNestedEmit() selector
            nonce: 1,
            ..Default::default()
        })
        .unwrap();

    assert!(!res2.result.is_success());

    // Get call traces with only_top_call = false (default)
    let call_config_all = CallConfig { only_top_call: Some(false), with_log: Some(false) };
    let call_frame_all = insp2
        .with_transaction_gas_used(res2.result.tx_gas_used())
        .geth_builder()
        .geth_call_traces(call_config_all, res2.result.tx_gas_used());

    // nestedEmitWithFailureAfterNestedEmit calls doubleNestedEmitWithSuccess which calls
    // nestedEmitWithSuccess So we should see nested calls when only_top_call = false
    assert_eq!(
        call_frame_all.calls.len(),
        1,
        "Should have one subcall for doubleNestedEmitWithSuccess"
    );
    assert!(call_frame_all.error.is_some(), "Top call should have an error");
    assert!(call_frame_all.calls[0].error.is_none(), "doubleNestedEmitWithSuccess should succeed");
    assert_eq!(
        call_frame_all.calls[0].calls.len(),
        1,
        "doubleNestedEmitWithSuccess should call nestedEmitWithSuccess"
    );
}

#[test]
fn test_geth_calltracer_nested_revert() {
    /*
    Test that verifies the behavior of only_top_call with the nestedRevert function.
    This function calls nestedEmitWithFailure which emits a log and then reverts.
    */
    let mut evm = Context::mainnet().with_db(CacheDB::new(EmptyDB::default())).build_mainnet();

    // Use the LogTracing contract with nestedRevert function
    let code = hex!("608060405234801561001057600080fd5b50610694806100206000396000f3fe60806040526004361061004e5760003560e01c80630332ed13146101af5780636ae1ad40146101c65780638384a002146101dd578063c8cc8494146101f4578063de7eb4f31461020b5761004f565b5b3373ffffffffffffffffffffffffffffffffffffffff167ff950957d2407bed19dc99b718b46b4ce6090c05589006dfb86fd22c34865b23e3460405161009591906104d4565b60405180910390a23073ffffffffffffffffffffffffffffffffffffffff16636ae1ad406040518163ffffffff1660e01b8152600401600060405180830381600087803b1580156100e557600080fd5b505af19250505080156100f6575060015b503073ffffffffffffffffffffffffffffffffffffffff16630332ed136040518163ffffffff1660e01b8152600401600060405180830381600087803b15801561013f57600080fd5b505af1925050508015610150575060015b503073ffffffffffffffffffffffffffffffffffffffff16638384a0026040518163ffffffff1660e01b8152600401600060405180830381600087803b15801561019957600080fd5b505af11580156101ad573d6000803e3d6000fd5b005b3480156101bb57600080fd5b506101c4610222565b005b3480156101d257600080fd5b506101db6102c5565b005b3480156101e957600080fd5b506101f2610357565b005b34801561020057600080fd5b506102096103a8565b005b34801561021757600080fd5b5061022061040a565b005b3073ffffffffffffffffffffffffffffffffffffffff1663de7eb4f36040518163ffffffff1660e01b8152600401600060405180830381600087803b15801561026a57600080fd5b505af115801561027e573d6000803e3d6000fd5b5050505060006102c3576040517f08c379a00000000000000000000000000000000000000000000000000000000081526004016102ba90610572565b60405180910390fd5b565b3373ffffffffffffffffffffffffffffffffffffffff167ff950957d2407bed19dc99b718b46b4ce6090c05589006dfb86fd22c34865b23e600060405161030c91906105d7565b60405180910390a26000610355576040517f08c379a000000000000000000000000000000000000000000000000000000000815260040161034c9061063e565b60405180910390fd5b565b3373ffffffffffffffffffffffffffffffffffffffff167ff950957d2407bed19dc99b718b46b4ce6090c05589006dfb86fd22c34865b23e600060405161039e91906105d7565b60405180910390a2565b3073ffffffffffffffffffffffffffffffffffffffff16636ae1ad406040518163ffffffff1660e01b8152600401600060405180830381600087803b1580156103f057600080fd5b505af1158015610404573d6000803e3d6000fd5b50505050565b3373ffffffffffffffffffffffffffffffffffffffff167ff950957d2407bed19dc99b718b46b4ce6090c05589006dfb86fd22c34865b23e600060405161045191906105d7565b60405180910390a23073ffffffffffffffffffffffffffffffffffffffff16638384a0026040518163ffffffff1660e01b8152600401600060405180830381600087803b1580156104a157600080fd5b505af11580156104b5573d6000803e3d6000fd5b50505050565b6000819050919050565b6104ce816104bb565b82525050565b60006020820190506104e960008301846104c5565b92915050565b600082825260208201905092915050565b7f6e6573746564456d6974576974684661696c75726541667465724e657374656460008201527f456d697400000000000000000000000000000000000000000000000000000000602082015250565b600061055c6024836104ef565b915061056782610500565b604082019050919050565b6000602082019050818103600083015261058b8161054f565b9050919050565b6000819050919050565b6000819050919050565b60006105c16105bc6105b784610592565b61059c565b6104bb565b9050919050565b6105d1816105a6565b82525050565b60006020820190506105ec60008301846105c8565b92915050565b7f6e6573746564456d6974576974684661696c7572650000000000000000000000600082015250565b60006106286015836104ef565b9150610633826105f2565b602082019050919050565b600060208201905081810360008301526106578161061b565b905091905056fea264697066735822122071d074b2a07496c0c9168e0a9fa623892624715f6fb50195649cbea96e486eed64736f6c634300080d0033");
    let deployer = Address::ZERO;
    let addr =
        deploy_contract(&mut evm, code.into(), deployer, SpecId::LONDON).created_address().unwrap();

    // Test with only_top_call = true
    let mut insp = TracingInspector::new(TracingInspectorConfig::default_geth());
    let mut evm = evm.with_inspector(&mut insp);

    // Call nestedRevert which calls nestedEmitWithFailure
    let res = evm
        .inspect_tx(TxEnv {
            caller: deployer,
            gas_limit: 1000000,
            kind: TransactTo::Call(addr),
            data: hex!("c8cc8494").into(), // nestedRevert() selector
            nonce: 1,
            ..Default::default()
        })
        .unwrap();

    assert!(!res.result.is_success());

    // Get call traces with only_top_call = true
    let call_config_top = CallConfig { only_top_call: Some(true), with_log: Some(false) };
    let call_frame_top = insp
        .with_transaction_gas_used(res.result.tx_gas_used())
        .geth_builder()
        .geth_call_traces(call_config_top, res.result.tx_gas_used());

    // With only_top_call = true, we should not see the subcall to nestedEmitWithFailure
    assert_eq!(call_frame_top.calls.len(), 0, "Should have no subcalls when only_top_call is true");
    assert!(call_frame_top.error.is_some(), "Top call should have an error");

    // Now test with only_top_call = false
    let mut insp2 = TracingInspector::new(TracingInspectorConfig::default_geth());
    let mut evm2 = Context::mainnet().with_db(CacheDB::new(EmptyDB::default())).build_mainnet();

    let addr2 = deploy_contract(&mut evm2, code.into(), deployer, SpecId::LONDON)
        .created_address()
        .unwrap();
    let mut evm2 = evm2.with_inspector(&mut insp2);

    let res2 = evm2
        .inspect_tx(TxEnv {
            caller: deployer,
            gas_limit: 1000000,
            kind: TransactTo::Call(addr2),
            data: hex!("c8cc8494").into(), // nestedRevert() selector
            nonce: 1,
            ..Default::default()
        })
        .unwrap();

    assert!(!res2.result.is_success());

    // Get call traces with only_top_call = false
    let call_config_all = CallConfig { only_top_call: Some(false), with_log: Some(false) };
    let call_frame_all = insp2
        .with_transaction_gas_used(res2.result.tx_gas_used())
        .geth_builder()
        .geth_call_traces(call_config_all, res2.result.tx_gas_used());

    // nestedRevert calls nestedEmitWithFailure, so we should see one subcall
    assert_eq!(call_frame_all.calls.len(), 1, "Should have one subcall to nestedEmitWithFailure");
    assert!(call_frame_all.error.is_some(), "Top call should have an error");
    assert!(
        call_frame_all.calls[0].error.is_some(),
        "nestedEmitWithFailure should also have an error"
    );

    // Test revert with topcall
    let mut insp3 =
        TracingInspector::new(TracingInspectorConfig::default_geth().set_record_logs(true));
    let mut evm3 = Context::mainnet().with_db(CacheDB::new(EmptyDB::default())).build_mainnet();

    let addr3 = deploy_contract(&mut evm3, code.into(), deployer, SpecId::LONDON)
        .created_address()
        .unwrap();
    let mut evm3 = evm3.with_inspector(&mut insp3);

    let res3 = evm3
        .inspect_tx(TxEnv {
            caller: deployer,
            gas_limit: 1000000,
            kind: TransactTo::Call(addr3),
            data: hex!("c8cc8494").into(), // nestedRevert() selector
            nonce: 1,
            ..Default::default()
        })
        .unwrap();

    assert!(!res3.result.is_success());

    // Get call traces with logs enabled and only_top_call = false
    let call_config_logs = CallConfig { only_top_call: Some(true), with_log: Some(true) };
    let top_call = insp3
        .with_transaction_gas_used(res3.result.tx_gas_used())
        .geth_builder()
        .geth_call_traces(call_config_logs, res3.result.tx_gas_used());

    // nestedEmitWithFailure emits a log before reverting, but since it reverts, the log should not
    // be included
    assert!(top_call.calls.is_empty(), "Should have no subcalls");
    assert!(top_call.logs.is_empty(), "Top call logs should be empty because it reverted");
    assert!(top_call.error.is_some(), "Top call should have an error");
    assert!(top_call.revert_reason.is_some(), "Top call should have a revert reason");
}

#[test]
fn test_geth_prestate_disable_code_in_diff_mode() {
    /*
    Test that verifies the disableCode flag works correctly in diff mode for PreStateTracer.
    When disableCode is true, code should be excluded from both pre and post states.
    */
    let mut evm = Context::mainnet().with_db(CacheDB::new(EmptyDB::default())).build_mainnet();

    // Deploy a simple contract
    let code = hex!("608060405234801561001057600080fd5b506103ac806100206000396000f3fe60806040526004361061003f5760003560e01c80630332ed131461014d5780636ae1ad40146101625780638384a00214610177578063de7eb4f31461018c575b60405134815233906000805160206103578339815191529060200160405180910390a2306001600160a01b0316636ae1ad406040518163ffffffff1660e01b8152600401600060405180830381600087803b15801561009d57600080fd5b505af19250505080156100ae575060015b50306001600160a01b0316630332ed136040518163ffffffff1660e01b8152600401600060405180830381600087803b1580156100ea57600080fd5b505af19250505080156100fb575060015b50306001600160a01b0316638384a0026040518163ffffffff1660e01b8152600401600060405180830381600087803b15801561013757600080fd5b505af115801561014b573d6000803e3d6000fd5b005b34801561015957600080fd5b5061014b6101a1565b34801561016e57600080fd5b5061014b610253565b34801561018357600080fd5b5061014b6102b7565b34801561019857600080fd5b5061014b6102dd565b306001600160a01b031663de7eb4f36040518163ffffffff1660e01b8152600401600060405180830381600087803b1580156101dc57600080fd5b505af11580156101f0573d6000803e3d6000fd5b505060405162461bcd60e51b8152602060048201526024808201527f6e6573746564456d6974576974684661696c75726541667465724e6573746564604482015263115b5a5d60e21b6064820152608401915061024a9050565b60405180910390fd5b6040516000815233906000805160206103578339815191529060200160405180910390a260405162461bcd60e51b81526020600482015260156024820152746e6573746564456d6974576974684661696c75726560581b604482015260640161024a565b6040516000815233906000805160206103578339815191529060200160405180910390a2565b6040516000815233906000805160206103578339815191529060200160405180910390a2306001600160a01b0316638384a0026040518163ffffffff1660e01b8152600401600060405180830381600087803b15801561033c57600080fd5b505af1158015610350573d6000803e3d6000fd5b5050505056fef950957d2407bed19dc99b718b46b4ce6090c05589006dfb86fd22c34865b23ea2646970667358221220090a696b9fbd22c7d1cc2a0b6d4a48c32d3ba892480713689a3145b73cfeb02164736f6c63430008130033");
    let deployer = Address::ZERO;
    let addr =
        deploy_contract(&mut evm, code.into(), deployer, SpecId::LONDON).created_address().unwrap();

    // Test with diff_mode=true and disable_code=true
    let prestate_config_no_code = PreStateConfig {
        diff_mode: Some(true),
        disable_code: Some(true),
        disable_storage: Some(false),
    };

    let mut insp = TracingInspector::new(TracingInspectorConfig::from_geth_prestate_config(
        &prestate_config_no_code,
    ));

    let db = evm.ctx.db().clone();
    let res = {
        let mut evm_with_insp = evm.with_inspector(&mut insp);
        evm_with_insp
            .inspect_tx(TxEnv {
                caller: deployer,
                gas_limit: 1000000,
                kind: TransactTo::Call(addr),
                data: hex!("8384a002").into(), // nestedEmitWithSuccess() selector
                nonce: 1,
                ..Default::default()
            })
            .unwrap()
    };
    assert!(res.result.is_success());

    let frame = insp
        .with_transaction_gas_used(res.result.tx_gas_used())
        .geth_builder()
        .geth_prestate_traces(&res, &prestate_config_no_code, db)
        .unwrap();

    // Verify that code is not present in either pre or post states when disable_code=true
    match frame {
        PreStateFrame::Diff(diff_mode) => {
            // Check that no account in pre state has code
            for account_state in diff_mode.pre.values() {
                assert!(
                    account_state.code.is_none(),
                    "Code should be None in pre state when disable_code=true"
                );
            }

            // Check that no account in post state has code
            for account_state in diff_mode.post.values() {
                assert!(
                    account_state.code.is_none(),
                    "Code should be None in post state when disable_code=true"
                );
            }
        }
        _ => panic!("Expected Diff mode PreStateFrame"),
    }

    // Now test with diff_mode=true and disable_code=false (default)
    // To see code in the diff, we need to deploy during the traced transaction
    let prestate_config_with_code = PreStateConfig {
        diff_mode: Some(true),
        disable_code: Some(false),
        disable_storage: Some(false),
    };

    let mut insp2 = TracingInspector::new(TracingInspectorConfig::from_geth_prestate_config(
        &prestate_config_with_code,
    ));
    let evm2 = Context::mainnet().with_db(CacheDB::new(EmptyDB::default())).build_mainnet();

    let db2 = evm2.ctx.db().clone();
    let res2 = {
        let mut evm2_with_insp = evm2.with_inspector(&mut insp2);
        // Deploy contract during traced transaction so code appears in diff
        evm2_with_insp
            .inspect_tx(TxEnv {
                caller: deployer,
                gas_limit: 1000000,
                kind: TransactTo::Create,
                data: code.into(),
                nonce: 0,
                ..Default::default()
            })
            .unwrap()
    };
    assert!(res2.result.is_success());

    let frame2 = insp2
        .with_transaction_gas_used(res2.result.tx_gas_used())
        .geth_builder()
        .geth_prestate_traces(&res2, &prestate_config_with_code, db2)
        .unwrap();

    // Verify that code IS present when disable_code=false
    match frame2 {
        PreStateFrame::Diff(diff_mode) => {
            let mut found_code = false;

            // Check pre state for accounts with code
            for (addr, account_state) in diff_mode.pre.iter() {
                if let Some(code) = &account_state.code {
                    assert!(
                        !code.is_empty(),
                        "Account {:?} in pre state has code field but it's empty",
                        addr
                    );
                    found_code = true;
                }
            }

            // Check post state for accounts with code
            for (addr, account_state) in diff_mode.post.iter() {
                if let Some(code) = &account_state.code {
                    assert!(
                        !code.is_empty(),
                        "Account {:?} in post state has code field but it's empty",
                        addr
                    );
                    found_code = true;
                }
            }

            assert!(
                found_code,
                "When disable_code=false, at least one account should have code in the diff"
            );
        }
        _ => panic!("Expected Diff mode PreStateFrame"),
    }
}

#[test]
fn test_geth_calltracer_null_bytes_revert_reason_omitted() {
    /*
    Test that verifies revertReason field is omitted when revert data contains only null bytes.
    This simulates scenarios where contract reverts with empty or null-byte-only data,
    ensuring compatibility with Geth behavior of omitting such meaningless revert reasons.
    */
    let mut evm = Context::mainnet().with_db(CacheDB::new(EmptyDB::default())).build_mainnet();

    // Deploy a simple contract that reverts with empty or null bytes
    // This bytecode reverts with 32 null bytes: revert(0, 32)
    // 60206000fd - PUSH1 32, PUSH1 0, REVERT
    let code = hex!("608060405234801561001057600080fd5b5060988061001f6000396000f3fe6080604052348015600f57600080fd5b506004361060285760003560e01c80633bc5de3014602d575b600080fd5b60336035565b005b60206000fd5b0000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000");

    let deployer = Address::ZERO;
    let addr =
        deploy_contract(&mut evm, code.into(), deployer, SpecId::LONDON).created_address().unwrap();

    let mut insp = TracingInspector::new(TracingInspectorConfig::default_geth());
    let mut evm = evm.with_inspector(&mut insp);

    // Call function that reverts with null bytes
    let res = evm
        .inspect_tx(TxEnv {
            caller: deployer,
            kind: TxKind::Call(addr),
            data: hex!("3bc5de30").into(), // call function selector
            gas_limit: 1_000_000,
            nonce: 1, // Set correct nonce after contract deployment
            ..Default::default()
        })
        .unwrap();

    let call_config = CallConfig::default();
    let call_frame = insp.geth_builder().geth_call_traces(call_config, res.result.tx_gas_used());

    assert!(call_frame.error.is_some(), "Call should have an error");

    assert!(
        call_frame.revert_reason.is_none(),
        "revertReason should be omitted for null-byte-only revert data"
    );

    // Test JSON serialization to ensure field is omitted
    assert!(
        !serde_json::to_value(&call_frame)
            .unwrap()
            .as_object()
            .unwrap()
            .contains_key("revertReason"),
        "revertReason field should not be present in JSON when containing only null bytes"
    );
}

#[test]
fn test_geth_prestate_diff_selfdestruct_london() {
    test_geth_prestate_diff_selfdestruct(SpecId::LONDON);
}

#[test]
fn test_geth_prestate_diff_selfdestruct_cancun() {
    test_geth_prestate_diff_selfdestruct(SpecId::CANCUN);
}

#[test]
fn test_geth_default_tracer_omits_empty_memory_return_data_and_refund() {
    let contract = address!("0xc000000000000000000000000000000000000003");
    let caller = address!("0xa000000000000000000000000000000000000003");
    // PUSH1 0x2a, PUSH1 0, MSTORE, STOP: only STOP sees non-empty memory.
    let code = hex!("602a60005200");

    let context = Context::mainnet()
        .with_db(CacheDB::<EmptyDB>::default())
        .modify_cfg_chained(|cfg| cfg.spec = SpecId::LONDON)
        .modify_db_chained(|db| {
            db.insert_account_info(
                contract,
                AccountInfo { code: Some(Bytecode::new_raw(code.into())), ..Default::default() },
            );
            db.insert_account_info(
                caller,
                AccountInfo {
                    balance: revm::primitives::U256::from(1_000_000_000),
                    ..Default::default()
                },
            );
        });

    let opts = GethDefaultTracingOptions::default().enable_memory().enable_return_data();
    let mut insp = TracingInspector::new(TracingInspectorConfig::from_geth_config(&opts));
    let mut evm = context.build_mainnet().with_inspector(&mut insp);

    let res = evm
        .inspect_tx(TxEnv {
            caller,
            gas_limit: 1_000_000,
            gas_price: 0,
            kind: TransactTo::Call(contract),
            data: Bytes::default(),
            nonce: 0,
            ..Default::default()
        })
        .unwrap();
    assert!(res.result.is_success(), "Transaction should succeed: {res:#?}");

    let frame =
        insp.with_transaction_gas_used(res.result.tx_gas_used()).geth_builder().geth_traces(
            res.result.tx_gas_used(),
            res.result.output().unwrap_or_default().clone(),
            opts,
        );

    let memory: Vec<_> = frame.struct_logs.iter().map(|log| log.memory.clone()).collect();
    let word = "0x000000000000000000000000000000000000000000000000000000000000002a".to_string();
    assert_eq!(memory, [None, None, None, Some(vec![word])]);
    assert!(frame
        .struct_logs
        .iter()
        .all(|log| log.return_data.is_none() && log.refund_counter.is_none()));

    let struct_logs = serde_json::to_value(&frame)
        .unwrap()
        .get("structLogs")
        .and_then(|value| value.as_array())
        .cloned()
        .unwrap();

    let has_memory: Vec<_> = struct_logs.iter().map(|log| log.get("memory").is_some()).collect();
    assert_eq!(has_memory, [false, false, false, true]);
    assert!(struct_logs
        .iter()
        .all(|log| log.get("returnData").is_none() && log.get("refund").is_none()));
}

#[test]
fn test_geth_default_tracer_includes_nonzero_refund() {
    let contract = address!("0xc000000000000000000000000000000000000004");
    // Clear a non-zero storage slot to earn a refund: PUSH1 0, PUSH1 0, SSTORE, STOP.
    let code = hex!("600060005500");

    let context = Context::mainnet()
        .with_db(CacheDB::<EmptyDB>::default())
        .modify_cfg_chained(|cfg| cfg.spec = SpecId::LONDON)
        .modify_db_chained(|db| {
            db.insert_account_info(
                contract,
                AccountInfo { code: Some(Bytecode::new_raw(code.into())), ..Default::default() },
            );
            db.insert_account_storage(contract, U256::ZERO, U256::from(1)).unwrap();
        });

    let mut insp = TracingInspector::new(TracingInspectorConfig::default_geth());
    let mut evm = context.build_mainnet().with_inspector(&mut insp);
    let res = evm
        .inspect_tx(TxEnv {
            gas_limit: 100_000,
            kind: TransactTo::Call(contract),
            ..Default::default()
        })
        .unwrap();
    assert!(res.result.is_success(), "Transaction should succeed: {res:#?}");

    let frame =
        insp.with_transaction_gas_used(res.result.tx_gas_used()).geth_builder().geth_traces(
            res.result.tx_gas_used(),
            res.result.output().unwrap_or_default().clone(),
            GethDefaultTracingOptions::default(),
        );
    let struct_logs =
        serde_json::to_value(&frame).unwrap()["structLogs"].as_array().cloned().unwrap();
    let refunds: Vec<_> = struct_logs.iter().map(|log| log.get("refund").cloned()).collect();
    assert_eq!(refunds, [None, None, None, Some(serde_json::json!(4800))]);
}

#[test]
fn test_geth_default_tracer_refund_spans_call_frames() {
    let parent = address!("0x00000000000000000000000000000000000000b0");
    let child = address!("0x00000000000000000000000000000000000000c1");
    let reverting_child = address!("0x00000000000000000000000000000000000000c2");
    // Each contract first clears its non-zero slot 0: PUSH1 0, PUSH1 0, SSTORE.
    let clear_slot = "6000600055";
    // PUSH1 0 (x5), PUSH20 target, GAS, CALL, POP.
    let call = |target: Address| format!("60006000600060006000{}{target:x}5af150", "73");
    let parent_code = format!("{clear_slot}{}{}00", call(child), call(reverting_child));
    let child_code = format!("{clear_slot}00");
    // Ends with PUSH1 0, PUSH1 0, REVERT.
    let reverting_child_code = format!("{clear_slot}60006000fd");

    let context = Context::mainnet()
        .with_db(CacheDB::<EmptyDB>::default())
        .modify_cfg_chained(|cfg| cfg.spec = SpecId::LONDON)
        .modify_db_chained(|db| {
            for (address, code) in [
                (parent, parent_code),
                (child, child_code),
                (reverting_child, reverting_child_code),
            ] {
                db.insert_account_info(
                    address,
                    AccountInfo {
                        code: Some(Bytecode::new_raw(hex::decode(code).unwrap().into())),
                        ..Default::default()
                    },
                );
                db.insert_account_storage(address, U256::ZERO, U256::from(1)).unwrap();
            }
        });

    let mut insp = TracingInspector::new(TracingInspectorConfig::default_geth());
    let mut evm = context.build_mainnet().with_inspector(&mut insp);
    let res = evm
        .inspect_tx(TxEnv {
            gas_limit: 1_000_000,
            kind: TransactTo::Call(parent),
            ..Default::default()
        })
        .unwrap();
    assert!(res.result.is_success(), "Transaction should succeed: {res:#?}");

    let frame =
        insp.with_transaction_gas_used(res.result.tx_gas_used()).geth_builder().geth_traces(
            res.result.tx_gas_used(),
            res.result.output().unwrap_or_default().clone(),
            GethDefaultTracingOptions::default(),
        );
    let refunds: Vec<_> = frame
        .struct_logs
        .iter()
        .map(|log| (log.depth, log.op.as_ref(), log.refund_counter.unwrap_or_default()))
        .collect();

    let clear = |depth, refund| {
        [(depth, "PUSH1", refund), (depth, "PUSH1", refund), (depth, "SSTORE", refund)]
    };
    let call = |refund| {
        let mut steps = vec![(1, "PUSH1", refund); 5];
        steps.extend([(1, "PUSH20", refund), (1, "GAS", refund), (1, "CALL", refund)]);
        steps
    };
    let mut expected = clear(1, 0).to_vec();
    // The child starts from the parent's refund and adds its own.
    expected.extend(call(4800));
    expected.extend(clear(2, 4800));
    expected.push((2, "STOP", 9600));
    expected.push((1, "POP", 9600));
    // The reverted child's refund is discarded on return.
    expected.extend(call(9600));
    expected.extend(clear(2, 9600));
    expected.extend([(2, "PUSH1", 14400), (2, "PUSH1", 14400), (2, "REVERT", 14400)]);
    expected.extend([(1, "POP", 9600), (1, "STOP", 9600)]);
    assert_eq!(refunds, expected);
}

#[test]
fn test_geth_refund_resets_between_top_level_calls() {
    let clearing = address!("0x00000000000000000000000000000000000000d1");
    let stopping = address!("0x00000000000000000000000000000000000000d2");

    let context = Context::mainnet()
        .with_db(CacheDB::<EmptyDB>::default())
        .modify_cfg_chained(|cfg| cfg.spec = SpecId::LONDON)
        .modify_db_chained(|db| {
            db.insert_account_info(
                clearing,
                AccountInfo {
                    code: Some(Bytecode::new_raw(hex!("600060005500").into())),
                    ..Default::default()
                },
            );
            db.insert_account_storage(clearing, U256::ZERO, U256::from(1)).unwrap();
            db.insert_account_info(
                stopping,
                AccountInfo {
                    code: Some(Bytecode::new_raw(hex!("00").into())),
                    ..Default::default()
                },
            );
        });

    let mut insp = TracingInspector::new(TracingInspectorConfig::default_geth());
    let mut evm = context.build_mainnet().with_inspector(&mut insp);
    for target in [clearing, stopping] {
        let res = evm
            .inspect_tx(TxEnv {
                gas_limit: 100_000,
                kind: TransactTo::Call(target),
                ..Default::default()
            })
            .unwrap();
        assert!(res.result.is_success(), "Transaction should succeed: {res:#?}");
    }

    let last = &insp.traces().nodes().last().unwrap().trace;
    assert_eq!(last.address, stopping);
    assert!(last.steps.iter().all(|step| step.gas_refund_counter == 0));
}

fn test_geth_prestate_diff_selfdestruct(spec_id: SpecId) {
    /*
    contract DummySelfDestruct {
        constructor() payable {}
        function close() public {
            selfdestruct(payable(msg.sender));
        }
    }
    */

    // simple contract that selfdestructs when a function is called
    let code = hex!("608080604052606b908160108239f3fe6004361015600c57600080fd5b6000803560e01c6343d726d614602157600080fd5b346032578060031936011260325733ff5b80fdfea2646970667358221220f393fc6be90126d52315ccd38ae6608ac4fd5bef4c59e119e280b2a2b149d0dc64736f6c63430008190033");

    let deployer = alloy_primitives::address!("341348115259a8bf69f1f50101c227fced83bac6");
    let value = alloy_primitives::U256::from(69);

    // Deploy the contract in a separate transaction first
    let mut context = Context::mainnet()
        .with_db(CacheDB::<EmptyDB>::default())
        .modify_db_chained(|db| {
            db.insert_account_info(
                deployer,
                revm::state::AccountInfo { balance: value, ..Default::default() },
            );
        })
        .modify_cfg_chained(|cfg| cfg.spec = spec_id);

    context.modify_tx(|tx| tx.value = value);
    let mut evm = context.build_mainnet();
    let output = deploy_contract(&mut evm, code.into(), deployer, spec_id);
    let addr = output.created_address().unwrap();

    // Create inspector with diff mode enabled
    let prestate_config = PreStateConfig {
        diff_mode: Some(true),
        disable_code: Some(false),
        disable_storage: Some(false),
    };
    let insp =
        TracingInspector::new(TracingInspectorConfig::from_geth_prestate_config(&prestate_config));

    let db = evm.ctx().db().clone();
    let mut evm = evm.with_inspector(insp);

    let res = evm
        .inspect_tx(TxEnv {
            caller: deployer,
            gas_limit: 1000000,
            kind: TransactTo::Call(addr),
            data: hex!("43d726d6").into(),
            nonce: 1,
            ..Default::default()
        })
        .unwrap();

    assert!(res.result.is_success(), "{res:#?}");

    // Get the prestate diff traces
    let insp = evm.into_inspector();
    let frame = insp
        .with_transaction_gas_used(res.result.tx_gas_used())
        .geth_builder()
        .geth_prestate_traces(&res, &prestate_config, db)
        .unwrap();

    match frame {
        PreStateFrame::Diff(diff_mode) => {
            // In LONDON, selfdestruct actually destroys the account
            // In CANCUN+, due to EIP-6780, selfdestruct on an existing contract only transfers
            // funds and doesn't actually destroy it
            let is_post_cancun = spec_id >= SpecId::CANCUN;

            if is_post_cancun {
                // In CANCUN+, the account is NOT selfdestructed (just balance transfer)
                // so it WILL be in post state with a changed balance
                assert!(
                    diff_mode.post.contains_key(&addr),
                    "In CANCUN+, non-selfdestructed account should be in post state"
                );
            } else {
                // In pre-CANCUN (e.g. LONDON), the account IS selfdestructed
                // so it should NOT be in the post state
                assert!(
                    !diff_mode.post.contains_key(&addr),
                    "Selfdestructed account should NOT be in post state (LONDON)"
                );

                // The account should be in pre state since it existed before
                assert!(
                    diff_mode.pre.contains_key(&addr),
                    "Selfdestructed account should be in pre state (LONDON)"
                );
            }
        }
        _ => panic!("Expected Diff mode PreStateFrame"),
    }
}

/// EIP-7708: Verifies that when a value-transferring CALL to a precompile occurs under AMSTERDAM,
/// the resulting EIP-7708 transfer log in the call tracer has `ETH_TRANSFER_LOG_ADDRESS` as its
/// emitter address — not the execution address of the call frame.
#[test]
fn test_geth_calltracer_logs_eip7708() {
    // Bytecode: CALL(0xFFFF gas, 0x01 ecrecover, 1 wei, 0, 0, 0, 0); STOP
    // This calls the ecrecover precompile with 1 wei of value.
    let code = hex!("60006000600060006001600161FFFFF100");
    let contract = address!("0xc000000000000000000000000000000000000001");
    let caller = address!("0xa000000000000000000000000000000000000001");

    let context = Context::mainnet()
        .with_db(CacheDB::<EmptyDB>::default())
        .modify_cfg_chained(|cfg| cfg.spec = SpecId::AMSTERDAM)
        .modify_db_chained(|db| {
            // Fund the contract so it can send 1 wei
            db.insert_account_info(
                contract,
                AccountInfo {
                    balance: revm::primitives::U256::from(1_000_000),
                    code: Some(Bytecode::new_raw(code.into())),
                    ..Default::default()
                },
            );
            // Fund the caller
            db.insert_account_info(
                caller,
                AccountInfo {
                    balance: revm::primitives::U256::from(1_000_000_000),
                    ..Default::default()
                },
            );
        });

    let mut insp =
        TracingInspector::new(TracingInspectorConfig::default_geth().set_record_logs(true));

    let mut evm = context.build_mainnet().with_inspector(&mut insp);

    let res = evm
        .inspect_tx(TxEnv {
            caller,
            gas_limit: 1_000_000,
            gas_price: 0,
            kind: TransactTo::Call(contract),
            data: Bytes::default(),
            nonce: 0,
            ..Default::default()
        })
        .unwrap();
    assert!(res.result.is_success(), "Transaction should succeed: {res:#?}");

    let call_frame = insp
        .with_transaction_gas_used(res.result.tx_gas_used())
        .geth_builder()
        .geth_call_traces(CallConfig::default().with_log(), res.result.tx_gas_used());

    // The top-level call should have one subcall (the CALL to ecrecover precompile).
    // Under AMSTERDAM with value transfer, the subcall to the precompile should have
    // EIP-7708 transfer logs forwarded to the inspector.
    //
    // Find the EIP-7708 log and verify its address is ETH_TRANSFER_LOG_ADDRESS.
    let mut found_eip7708_log = false;

    // Check top-level logs
    for log in &call_frame.logs {
        if log.address == Some(ETH_TRANSFER_LOG_ADDRESS) {
            found_eip7708_log = true;
        }
    }

    // Check subcall logs (the precompile call frame)
    for subcall in &call_frame.calls {
        for log in &subcall.logs {
            if log.address == Some(ETH_TRANSFER_LOG_ADDRESS) {
                found_eip7708_log = true;
            }
            // The log address must NOT be the contract address or the precompile address;
            // it must be the ETH_TRANSFER_LOG_ADDRESS for EIP-7708 logs.
            assert_ne!(
                log.address,
                Some(contract),
                "EIP-7708 log address should not be the contract address"
            );
        }
    }

    assert!(found_eip7708_log, "Expected at least one EIP-7708 transfer log");
}

/// Verifies that regular LOG opcode emissions still have the correct contract address
/// as the log emitter in call tracer output.
#[test]
fn test_geth_calltracer_logs_address_regular() {
    // Bytecode: LOG0 with 0 bytes of data, then STOP
    // PUSH1 0x00  // size = 0
    // PUSH1 0x00  // offset = 0
    // LOG0
    // STOP
    let code = hex!("60006000A000");
    let contract = address!("0xc000000000000000000000000000000000000002");
    let caller = address!("0xa000000000000000000000000000000000000002");

    let context = Context::mainnet()
        .with_db(CacheDB::<EmptyDB>::default())
        .modify_cfg_chained(|cfg| cfg.spec = SpecId::LONDON)
        .modify_db_chained(|db| {
            db.insert_account_info(
                contract,
                AccountInfo { code: Some(Bytecode::new_raw(code.into())), ..Default::default() },
            );
            db.insert_account_info(
                caller,
                AccountInfo {
                    balance: revm::primitives::U256::from(1_000_000_000),
                    ..Default::default()
                },
            );
        });

    let mut insp =
        TracingInspector::new(TracingInspectorConfig::default_geth().set_record_logs(true));

    let mut evm = context.build_mainnet().with_inspector(&mut insp);

    let res = evm
        .inspect_tx(TxEnv {
            caller,
            gas_limit: 1_000_000,
            gas_price: 0,
            kind: TransactTo::Call(contract),
            data: Bytes::default(),
            nonce: 0,
            ..Default::default()
        })
        .unwrap();
    assert!(res.result.is_success(), "Transaction should succeed: {res:#?}");

    let call_frame = insp
        .with_transaction_gas_used(res.result.tx_gas_used())
        .geth_builder()
        .geth_call_traces(CallConfig::default().with_log(), res.result.tx_gas_used());

    // The top-level call should have one log with the contract address as the emitter.
    assert_eq!(call_frame.logs.len(), 1, "Expected exactly one log");
    assert_eq!(
        call_frame.logs[0].address,
        Some(contract),
        "Regular log should have the contract address as emitter"
    );
}

/// Regression test: verifies that when proxy A performs a DELEGATECALL into implementation B,
/// and B's code emits a log, the log emitter in the call tracer output is A (the execution
/// context / proxy), not B (the bytecode / implementation address).
///
/// This guards the `CallLog.address` model change: we now preserve `Log.address` from the EVM
/// rather than reconstructing it from `execution_address()`.
#[test]
fn test_geth_calltracer_logs_delegatecall() {
    let proxy = address!("0xAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA");
    let implementation = address!("0xBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB");
    let caller = address!("0xa000000000000000000000000000000000000099");

    // Implementation bytecode: LOG0(offset=0, size=0); STOP
    let impl_code = hex!("60006000A000");

    // Proxy bytecode: DELEGATECALL(gas=0xFFFF, addr=implementation, 0, 0, 0, 0); STOP
    let proxy_code = {
        let mut code = Vec::new();
        code.extend_from_slice(&hex!("6000600060006000")); // retSize, retOffset, argsSize,
                                                           // argsOffset
        code.push(0x73); // PUSH20
        code.extend_from_slice(implementation.as_slice()); // implementation address
        code.extend_from_slice(&hex!("61FFFF")); // PUSH2 gas
        code.push(0xF4); // DELEGATECALL
        code.push(0x00); // STOP
        Bytes::from(code)
    };

    let context = Context::mainnet()
        .with_db(CacheDB::<EmptyDB>::default())
        .modify_cfg_chained(|cfg| cfg.spec = SpecId::LONDON)
        .modify_db_chained(|db| {
            db.insert_account_info(
                proxy,
                AccountInfo { code: Some(Bytecode::new_raw(proxy_code)), ..Default::default() },
            );
            db.insert_account_info(
                implementation,
                AccountInfo {
                    code: Some(Bytecode::new_raw(impl_code.into())),
                    ..Default::default()
                },
            );
            db.insert_account_info(
                caller,
                AccountInfo {
                    balance: revm::primitives::U256::from(1_000_000_000),
                    ..Default::default()
                },
            );
        });

    let mut insp =
        TracingInspector::new(TracingInspectorConfig::default_geth().set_record_logs(true));

    let mut evm = context.build_mainnet().with_inspector(&mut insp);

    let res = evm
        .inspect_tx(TxEnv {
            caller,
            gas_limit: 1_000_000,
            gas_price: 0,
            kind: TransactTo::Call(proxy),
            data: Bytes::default(),
            nonce: 0,
            ..Default::default()
        })
        .unwrap();
    assert!(res.result.is_success(), "Transaction should succeed: {res:#?}");

    let call_frame = insp
        .with_transaction_gas_used(res.result.tx_gas_used())
        .geth_builder()
        .geth_call_traces(CallConfig::default().with_log(), res.result.tx_gas_used());

    // The top-level call is to the proxy. It should have one subcall (the DELEGATECALL).
    assert_eq!(call_frame.calls.len(), 1, "Expected one subcall (DELEGATECALL)");

    let delegate_frame = &call_frame.calls[0];
    assert_eq!(delegate_frame.typ, "DELEGATECALL");
    assert_eq!(delegate_frame.logs.len(), 1, "DELEGATECALL frame should contain the emitted log");

    // The log emitter must be the proxy (execution context), not the implementation.
    assert_eq!(
        delegate_frame.logs[0].address,
        Some(proxy),
        "Log emitter in DELEGATECALL frame must be the proxy (execution context)"
    );
    assert_ne!(
        delegate_frame.logs[0].address,
        Some(implementation),
        "Log emitter must NOT be the implementation (bytecode) address"
    );
}

/// Execute real bytecode and compare capped capture with the complete execution.
#[test]
fn test_geth_opcode_limit() {
    let account = address!("1000000000000000000000000000000000000001");
    let child = address!("00000000000000000000000000000000000000ff");
    for terminal in [opcode::RETURN, opcode::REVERT, opcode::INVALID] {
        // Call a child, then return/revert with one byte (0x2a), or halt exceptionally.
        let mut code = hex!("6000600060006000600060ff61fffff150602a60005360016000").to_vec();
        code.push(terminal);
        let run = |inspector: &mut TracingInspector, opts: GethDefaultTracingOptions| {
            let context =
                Context::mainnet().with_db(CacheDB::<EmptyDB>::default()).modify_db_chained(|db| {
                    for (addr, code) in
                        [(account, Bytes::from(code.clone())), (child, hex!("60015000").into())]
                    {
                        db.insert_account_info(
                            addr,
                            AccountInfo {
                                code: Some(Bytecode::new_raw(code)),
                                ..Default::default()
                            },
                        );
                    }
                });
            let result = context
                .build_mainnet()
                .with_inspector(&mut *inspector)
                .inspect_tx(TxEnv {
                    kind: TxKind::Call(account),
                    gas_limit: 200_000,
                    ..Default::default()
                })
                .unwrap()
                .result;
            inspector.geth_builder().geth_traces(
                result.tx_gas_used(),
                result.output().cloned().unwrap_or_default(),
                opts,
            )
        };
        let mut unlimited = TracingInspector::new(TracingInspectorConfig::default_geth());
        let full = run(&mut unlimited, GethDefaultTracingOptions::default());
        assert!(full.struct_logs.len() > 12);
        assert_eq!(full.struct_logs[8].depth, 2);
        assert_eq!(full.struct_logs[11].depth, 1);
        assert_eq!(full.failed, terminal != opcode::RETURN);
        assert_eq!(
            full.return_value,
            if terminal == opcode::INVALID { Bytes::new() } else { hex!("2a").into() }
        );
        // Includes caps before CALL, on CALL, in the child, and after returning to the parent.
        for limit in [None, Some(0), Some(2), Some(8), Some(9), Some(12), Some(u64::MAX)] {
            let opts = GethDefaultTracingOptions { limit, ..Default::default() };
            let expected_len = limit.filter(|n| *n != 0).map_or(full.struct_logs.len(), |n| {
                full.struct_logs.len().min(usize::try_from(n).unwrap_or(usize::MAX))
            });
            let mut expected = full.clone();
            expected.struct_logs.truncate(expected_len);
            let mut inspector =
                TracingInspector::new(TracingInspectorConfig::from_geth_config(&opts));
            for _ in 0..2 {
                let actual = run(&mut inspector, opts);
                assert_eq!(actual, expected, "limit {limit:?}, terminal {terminal}");
                assert_eq!(
                    inspector.traces().nodes().iter().map(|n| n.trace.steps.len()).sum::<usize>(),
                    expected_len
                );
                inspector.fuse();
            }
            // Builder options also apply to already collected unlimited traces.
            assert_eq!(
                unlimited.geth_builder().geth_traces(full.gas, full.return_value.clone(), opts),
                expected
            );
        }
    }
}

#[test]
fn test_geth_opcode_limit_ignores_named_tracers() {
    for tracer in
        [GethDebugBuiltInTracerType::CallTracer, GethDebugBuiltInTracerType::Erc7562Tracer]
    {
        let opts = GethDebugTracingOptions {
            tracer: Some(GethDebugTracerType::BuiltInTracer(tracer)),
            config: GethDefaultTracingOptions { limit: Some(2), ..Default::default() },
            ..Default::default()
        };
        let inspector = DebugInspector::new(opts).unwrap();
        let config = match &inspector {
            DebugInspector::CallTracer(inspector, _)
            | DebugInspector::Erc7562Tracer(inspector, _) => inspector.config(),
            _ => panic!("unexpected tracer"),
        };
        assert_eq!(config.step_limit, None);
    }
}

/// Exercise JSON options, tracer dispatch, EVM execution, and serialized trace output together.
#[test]
fn test_geth_opcode_limit_end_to_end() {
    use serde_json::{json, Value};

    let account = address!("1000000000000000000000000000000000000001");
    let child = address!("00000000000000000000000000000000000000ff");
    for terminal in [opcode::RETURN, opcode::REVERT] {
        let run = |options: Value| {
            let options: GethDebugTracingOptions = serde_json::from_value(options).unwrap();
            let mut inspector = DebugInspector::new(options).unwrap();
            // Execute a child call, then write and return/revert with 0x2a after capture stops.
            let mut code = hex!("6000600060006000600060ff61fffff150602a60005360016000").to_vec();
            code.push(terminal);
            let context =
                Context::mainnet().with_db(CacheDB::<EmptyDB>::default()).modify_db_chained(|db| {
                    for (addr, code) in
                        [(account, Bytes::from(code)), (child, hex!("60015000").into())]
                    {
                        db.insert_account_info(
                            addr,
                            AccountInfo {
                                code: Some(Bytecode::new_raw(code)),
                                ..Default::default()
                            },
                        );
                    }
                });
            let mut evm = context.build_mainnet().with_inspector(&mut inspector);
            let result = evm
                .inspect_tx(TxEnv {
                    kind: TxKind::Call(account),
                    gas_limit: 200_000,
                    ..Default::default()
                })
                .unwrap();
            assert_eq!(result.result.is_success(), terminal == opcode::RETURN);
            assert_eq!(result.result.output().unwrap(), &Bytes::from_static(&[0x2a]));

            let (ctx, inspector) = evm.ctx_inspector();
            let tx = ctx.tx().clone();
            let block = ctx.block().clone();
            let trace = inspector.get_result(None, &tx, &block, &result, ctx.db_mut()).unwrap();
            (serde_json::to_value(trace).unwrap(), result.result.tx_gas_used())
        };

        let (full, gas_used) = run(json!({}));
        assert_eq!(full["gas"], gas_used);
        assert_eq!(full["failed"], terminal == opcode::REVERT);
        assert_eq!(full["returnValue"], "0x2a");
        let steps = full["structLogs"].as_array().unwrap();
        assert!(steps.len() > 12);
        assert_eq!(steps[8]["depth"], 2);
        assert_eq!(steps[11]["depth"], 1);

        // The cap must count steps across call frames, including a cap inside the child.
        for limit in [2, 9, 12] {
            let (limited, limited_gas) = run(json!({ "limit": limit }));
            let mut expected = full.clone();
            expected["structLogs"].as_array_mut().unwrap().truncate(limit);
            assert_eq!(limited, expected);
            assert_eq!(limited_gas, gas_used);
        }
        assert_eq!(run(json!({ "limit": 0 })).0, full);

        // The same JSON option must not truncate named tracer output.
        let calls = run(json!({ "tracer": "callTracer" })).0;
        assert_eq!(calls["calls"].as_array().unwrap().len(), 1);
        assert_eq!(run(json!({ "tracer": "callTracer", "limit": 2 })).0, calls);
    }
}

#[test]
fn test_geth_execution_out_of_gas_is_not_runtime_out_of_gas() {
    let recipient = address!("1000000000000000000000000000000000000002");
    for spec in [SpecId::OSAKA, SpecId::AMSTERDAM] {
        let context = Context::mainnet()
            .with_db(CacheDB::<EmptyDB>::default())
            .modify_cfg_chained(|cfg| cfg.set_spec_and_mainnet_gas_params(spec))
            .modify_db_chained(|db| {
                // JUMPDEST PUSH1 0 JUMP loops until execution gas is exhausted.
                db.insert_account_info(
                    recipient,
                    AccountInfo {
                        code: Some(Bytecode::new_raw(hex!("5b600056").into())),
                        ..Default::default()
                    },
                );
            });
        let mut inspector =
            DebugInspector::new(GethDebugTracingOptions::call_tracer(CallConfig::default()))
                .unwrap();
        let mut evm = context.build_mainnet().with_inspector(&mut inspector);
        let res = evm
            .inspect_tx(TxEnv {
                kind: TxKind::Call(recipient),
                gas_limit: 50_000,
                ..Default::default()
            })
            .unwrap();
        assert!(res.result.is_halt());
        let (ctx, inspector) = evm.ctx_inspector();
        let DebugInspector::CallTracer(inner, _) = &*inspector else {
            panic!("expected call tracer");
        };
        assert!(inner.traces().nodes()[0].trace.status.is_some());
        let tx = ctx.tx().clone();
        let block = ctx.block().clone();
        let trace = inspector.get_result(None, &tx, &block, &res, ctx.db_mut()).unwrap();
        let GethTrace::CallTracer(frame) = trace else { panic!("expected call trace") };
        assert_eq!(frame.to, Some(recipient));
        assert_eq!(frame.error.as_deref(), Some("out of gas"));
        let amsterdam = spec == SpecId::AMSTERDAM;
        assert_eq!(frame.execution_gas_used, amsterdam.then_some(U256::from(50_000)));
        assert_eq!(frame.state_gas_used, amsterdam.then_some(U256::ZERO));
    }
}

#[test]
fn test_geth_mux_root_gas_at_state_gas_boundary() {
    let caller = address!("1000000000000000000000000000000000000001");
    let recipient = address!("1000000000000000000000000000000000000002");
    let context = Context::mainnet()
        .with_db(CacheDB::<EmptyDB>::default())
        .modify_cfg_chained(|cfg| cfg.set_spec_and_mainnet_gas_params(SpecId::AMSTERDAM))
        .modify_db_chained(|db| {
            db.insert_account_info(caller, AccountInfo::from_balance(U256::from(1_000_000)));
        });
    let options = serde_json::json!({
        "tracer": "muxTracer",
        "tracerConfig": { "callTracer": {} },
    });
    let mut inspector = DebugInspector::new(serde_json::from_value(options).unwrap()).unwrap();
    let mut evm = context.build_mainnet().with_inspector(&mut inspector);
    let res = evm
        .inspect_tx(TxEnv {
            caller,
            kind: TxKind::Call(recipient),
            value: U256::ONE,
            gas_limit: 204_600,
            ..Default::default()
        })
        .unwrap();
    assert!(res.result.is_success(), "{res:?}");
    assert_eq!(res.result.tx_gas_used(), 204_600);
    let (ctx, inspector) = evm.ctx_inspector();
    let tx = ctx.tx().clone();
    let block = ctx.block().clone();
    let trace = inspector.get_result(None, &tx, &block, &res, ctx.db_mut()).unwrap();
    let frame = serde_json::to_value(trace).unwrap();
    assert_eq!(frame["callTracer"]["gas"], serde_json::json!(U256::from(tx.gas_limit)));
    assert_eq!(frame["callTracer"]["gasUsed"], serde_json::json!(U256::from(204_600)));
    assert_eq!(frame["callTracer"].get("error"), None);
}

#[test]
fn test_geth_4byte_tracer_skips_precompiles() {
    // STATICCALL the sha256 precompile with 36 bytes, then an empty account with 4 bytes.
    let code = hex!("600060006024600060025afa50600060006004600061dead5afa5000").into();
    let opts = serde_json::from_value(serde_json::json!({ "tracer": "4byteTracer" })).unwrap();
    let (trace, _) = trace_contract(SpecId::PRAGUE, opts, code);

    match trace {
        GethTrace::FourByteTracer(frame) => {
            assert_eq!(frame.0, std::collections::BTreeMap::from([("0x00000000-0".into(), 1)]));
        }
        _ => panic!("Expected FourByteTracer"),
    }
}

#[test]
fn test_geth_failed_root_logs() {
    let contract = address!("1000000000000000000000000000000000000001");
    for (code, error) in [
        ("60006000a000", None),
        ("60006000a060006000fd", Some("execution reverted")),
        ("60006000a0fe", Some("invalid opcode: INVALID")),
        ("60006000a05b600556", Some("out of gas")),
    ] {
        let code = code.parse::<Bytes>().unwrap();
        for create in [false, true] {
            let context = Context::mainnet()
                .with_db(CacheDB::<EmptyDB>::default())
                .modify_cfg_chained(|cfg| cfg.set_spec_and_mainnet_gas_params(SpecId::LONDON))
                .modify_db_chained(|db| {
                    db.insert_account_info(
                        contract,
                        AccountInfo {
                            code: Some(Bytecode::new_raw(code.clone())),
                            ..Default::default()
                        },
                    );
                });
            let mut inspector = TracingInspector::new(
                TracingInspectorConfig::from_geth_call_config(&CallConfig::default().with_log()),
            );
            let mut evm = context.build_mainnet().with_inspector(&mut inspector);
            let res = evm
                .inspect_tx(TxEnv {
                    kind: if create { TxKind::Create } else { TxKind::Call(contract) },
                    data: if create { code.clone() } else { Bytes::new() },
                    gas_limit: 100_000,
                    ..Default::default()
                })
                .unwrap();
            assert_eq!(res.result.is_success(), error.is_none());
            assert_eq!(res.result.logs().len(), usize::from(error.is_none()));
            // The inspector records the emitted log even when execution rolls it back.
            assert_eq!(inspector.traces().nodes()[0].logs.len(), 1);
            let builder = inspector.geth_builder();

            for with_log in [false, true] {
                let expected_logs = usize::from(with_log && error.is_none());
                for only_top_call in [false, true] {
                    let frame = builder.geth_call_traces(
                        CallConfig { with_log: Some(with_log), only_top_call: Some(only_top_call) },
                        res.result.tx_gas_used(),
                    );
                    assert_eq!(frame.error.as_deref(), error);
                    assert_eq!(frame.logs.len(), expected_logs);
                    if expected_logs == 0 {
                        assert_eq!(serde_json::to_value(frame).unwrap().get("logs"), None);
                    }
                }

                let frame = builder.geth_erc7562_traces(
                    Erc7562Config { with_log: Some(with_log), ..Default::default() },
                    res.result.tx_gas_used(),
                    EmptyDB::default(),
                );
                assert_eq!(frame.error.as_deref(), error);
                assert_eq!(frame.logs.len(), expected_logs);
                if expected_logs == 0 {
                    assert_eq!(serde_json::to_value(frame).unwrap().get("logs"), None);
                }
            }
        }
    }
}
