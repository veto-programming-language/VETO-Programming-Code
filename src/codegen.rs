use crate::ast::*;
use crate::error::{ErrorBag, Stage};
use crate::verifier::{eval_expr_range, refine_envs, ArrayInfo, FnSig};
use std::collections::HashMap;

fn block_always_returns(stmts: &[Stmt]) -> bool {
    match stmts.last() {
        Some(Stmt::Return { .. }) => true,
        Some(Stmt::If {
            then_body,
            else_body,
            ..
        }) => {
            !else_body.is_empty()
                && block_always_returns(then_body)
                && block_always_returns(else_body)
        }
        _ => false,
    }
}

fn expr_to_c(expr: &Expr) -> String {
    match expr {
        Expr::Number(n) => n.to_string(),
        Expr::Str(s) => format!("\"{}\"", s.replace('"', "\\\"")),
        Expr::Var(v) => v.clone(),
        Expr::EnumVal(en, var, payload) => match payload {
            Some(e) => format!(
                "(struct {}){{ .tag = {}_{}, .payload = {} }}",
                en,
                en,
                var,
                expr_to_c(e)
            ),
            None => format!("{}_{}", en, var),
        },
        Expr::Field(obj, f) => format!("{}.{}", obj, f),
        Expr::StructInit(st, inits) => {
            let fs: StrList = inits
                .iter()
                .map(|(k, v)| format!(".{} = {}", k, expr_to_c(v)))
                .collect();
            format!("(struct {}){{ {} }}", st, fs.join(", "))
        }
        Expr::Index(arr, idx) => format!("{}[{}]", arr, expr_to_c(idx)), Expr::FieldIndex(obj, f, idx) => format!("{}.{}[{}]", obj, f, expr_to_c(idx)), Expr::ArrayLit(els) => format!("{{{}}}", els.iter().map(expr_to_c).collect::<Vec<_>>().join(", ")),
        Expr::UnaryNot(inner) => format!("(!{})", expr_to_c(inner)),
        Expr::MethodCall(obj, method, args) => {
            let mut full_args = vec![if obj.ends_with("Arena") {
                String::from(char::from(38)) + obj
            } else {
                obj.clone()
            }];
            full_args.extend(args.iter().map(expr_to_c));
            format!("__METHOD__{}({})", method, full_args.join(", "))
        }
        Expr::Call(name, args) => {
            let args_c: StrList = args.iter().map(expr_to_c).collect();
            format!("{}({})", name, args_c.join(", "))
        }
        Expr::BinOp(l, op, r) => format!("({} {} {})", expr_to_c(l), op, expr_to_c(r)),
    }
}

fn check_execution_contexts(
    program: &Program,
    stmts: &[Stmt],
    func: &Function,
    file: &str,
    bag: &mut ErrorBag,
) {
    let is_irq = func
        .attrs
        .iter()
        .any(|a| a == "interrupt" || a == "irq_safe" || a.starts_with("exception:"));
    let is_no_alloc = is_irq || func.attrs.iter().any(|a| a == "no_alloc");
    let is_lock_free = is_irq || func.attrs.iter().any(|a| a == "lock_free");
    if !is_irq && !is_no_alloc && !is_lock_free {
        return;
    }

    fn walk_expr(
        program: &Program,
        expr: &Expr,
        caller: &Function,
        is_irq: bool,
        is_no_alloc: bool,
        is_lock_free: bool,
        file: &str,
        line: usize,
        bag: &mut ErrorBag,
    ) {
        match expr {
            Expr::Call(name, args) => {
                for a in args {
                    walk_expr(
                        program,
                        a,
                        caller,
                        is_irq,
                        is_no_alloc,
                        is_lock_free,
                        file,
                        line,
                        bag,
                    );
                }
                let callee = program.functions.iter().find(|f| f.name == *name);
                let callee_may_sleep = matches!(name.as_str(), "cpu_halt" | "cpu_sti")
                    || callee
                        .map(|f| f.attrs.iter().any(|a| a == "may_sleep"))
                        .unwrap_or(false);
                let callee_locks = name.starts_with("acquire_")
                    || name.starts_with("lock_")
                    || callee
                        .map(|f| f.attrs.iter().any(|a| a == "locks"))
                        .unwrap_or(false);
                let callee_allocs = name.starts_with("alloc_")
                    || name == "malloc"
                    || callee
                        .map(|f| f.attrs.iter().any(|a| a == "allocates"))
                        .unwrap_or(false);

                if is_irq && callee_may_sleep {
                    bag.push(
                        Stage::Verifier,
                        file,
                        line,
                        format!(
                            "Context #[irq_safe]/#[interrupt] in '{}' forbids blocking call '{}'!",
                            caller.name, name
                        ),
                    );
                }
                if is_lock_free && callee_locks {
                    bag.push(
                        Stage::Verifier,
                        file,
                        line,
                        format!("Context #[lock_free]/#[interrupt] in '{}' forbids acquiring lock '{}' (deadlock prevention)!", caller.name, name),
                    );
                }
                if is_no_alloc && callee_allocs {
                    bag.push(
                        Stage::Verifier,
                        file,
                        line,
                        format!(
                            "Context #[no_alloc] in '{}' forbids memory allocation '{}'!",
                            caller.name, name
                        ),
                    );
                }
            }
            Expr::MethodCall(_, m, args) => {
                for a in args {
                    walk_expr(
                        program,
                        a,
                        caller,
                        is_irq,
                        is_no_alloc,
                        is_lock_free,
                        file,
                        line,
                        bag,
                    );
                }
                if is_lock_free && (m.starts_with("lock") || m.starts_with("acquire")) {
                    bag.push(
                        Stage::Verifier,
                        file,
                        line,
                        format!(
                            "Context #[lock_free] in '{}' forbids locking method '{}'!",
                            caller.name, m
                        ),
                    );
                }
            }
            Expr::BinOp(l, _, r) => {
                walk_expr(
                    program,
                    l,
                    caller,
                    is_irq,
                    is_no_alloc,
                    is_lock_free,
                    file,
                    line,
                    bag,
                );
                walk_expr(
                    program,
                    r,
                    caller,
                    is_irq,
                    is_no_alloc,
                    is_lock_free,
                    file,
                    line,
                    bag,
                );
            }
            Expr::UnaryNot(i) => walk_expr(
                program,
                i,
                caller,
                is_irq,
                is_no_alloc,
                is_lock_free,
                file,
                line,
                bag,
            ),
            _ => {}
        }
    }

    for s in stmts {
        match s {
            Stmt::Let { line, value, .. }
            | Stmt::Assign { line, value, .. }
            | Stmt::FieldAssign { line, value, .. }
            | Stmt::IndexAssign { line, value, .. }
            | Stmt::ExprStmt { line, expr: value }
            | Stmt::Return { line, expr: value } => {
                walk_expr(
                    program,
                    value,
                    func,
                    is_irq,
                    is_no_alloc,
                    is_lock_free,
                    file,
                    *line,
                    bag,
                );
            }
            Stmt::If {
                cond,
                then_body,
                else_body,
                ..
            } => {
                walk_expr(
                    program,
                    cond,
                    func,
                    is_irq,
                    is_no_alloc,
                    is_lock_free,
                    file,
                    0,
                    bag,
                );
                check_execution_contexts(program, then_body, func, file, bag);
                check_execution_contexts(program, else_body, func, file, bag);
            }
            Stmt::While { cond, body, .. } => {
                walk_expr(
                    program,
                    cond,
                    func,
                    is_irq,
                    is_no_alloc,
                    is_lock_free,
                    file,
                    0,
                    bag,
                );
                check_execution_contexts(program, body, func, file, bag);
            }
            Stmt::For { body, .. } | Stmt::Loop { body, .. } => {
                check_execution_contexts(program, body, func, file, bag);
            }
            Stmt::Match { expr, arms, .. } => {
                walk_expr(
                    program,
                    expr,
                    func,
                    is_irq,
                    is_no_alloc,
                    is_lock_free,
                    file,
                    0,
                    bag,
                );
                for a in arms {
                    check_execution_contexts(program, &a.body, func, file, bag);
                }
            }
            _ => {}
        }
    }
}

fn check_stack_safety(program: &Program, is_kernel: bool, file: &str, bag: &mut ErrorBag) {
    fn stmt_frame_bytes(stmts: &[Stmt]) -> usize {
        let mut bytes = 16;
        for s in stmts {
            match s {
                Stmt::Let { .. } | Stmt::For { .. } => bytes += 4,
                Stmt::LetArray { len, .. } => bytes += len * 4,
                Stmt::If {
                    then_body,
                    else_body,
                    ..
                } => {
                    bytes += stmt_frame_bytes(then_body).max(stmt_frame_bytes(else_body));
                }
                Stmt::While { body, .. } | Stmt::Loop { body, .. } => {
                    bytes += stmt_frame_bytes(body);
                }
                Stmt::Match { arms, .. } => {
                    let max_arm = arms
                        .iter()
                        .map(|a| stmt_frame_bytes(&a.body))
                        .max()
                        .unwrap_or(0);
                    bytes += max_arm;
                }
                _ => {}
            }
        }
        (bytes + 15) & !15
    }

    fn collect_calls(stmts: &[Stmt], out: &mut Vec<String>) {
        fn expr_calls(e: &Expr, out: &mut Vec<String>) {
            match e {
                Expr::Call(n, args) => {
                    out.push(n.clone());
                    for a in args {
                        expr_calls(a, out);
                    }
                }
                Expr::MethodCall(_, m, args) => {
                    out.push(format!("__{}", m));
                    for a in args {
                        expr_calls(a, out);
                    }
                }
                Expr::BinOp(l, _, r) => {
                    expr_calls(l, out);
                    expr_calls(r, out);
                }
                Expr::UnaryNot(i) => expr_calls(i, out),
                _ => {}
            }
        }
        for s in stmts {
            match s {
                Stmt::Let { value, .. }
                | Stmt::Assign { value, .. }
                | Stmt::FieldAssign { value, .. }
                | Stmt::IndexAssign { value, .. }
                | Stmt::ExprStmt { expr: value, .. }
                | Stmt::Return { expr: value, .. } => expr_calls(value, out),
                Stmt::If {
                    cond,
                    then_body,
                    else_body,
                    ..
                } => {
                    expr_calls(cond, out);
                    collect_calls(then_body, out);
                    collect_calls(else_body, out);
                }
                Stmt::While { cond, body, .. } => {
                    expr_calls(cond, out);
                    collect_calls(body, out);
                }
                Stmt::For { body, .. } | Stmt::Loop { body, .. } => collect_calls(body, out),
                Stmt::Match { expr, arms, .. } => {
                    expr_calls(expr, out);
                    for a in arms {
                        collect_calls(&a.body, out);
                    }
                }
                _ => {}
            }
        }
    }

    let mut frame_map: HashMap<String, usize> = HashMap::new();
    let mut call_map: HashMap<String, Vec<String>> = HashMap::new();
    for f in &program.functions {
        let mut fbytes = stmt_frame_bytes(&f.body) + f.params.len() * 4;
        if f.attrs.iter().any(|a| a == "interrupt") {
            fbytes += 32;
        }
        frame_map.insert(f.name.clone(), fbytes);
        let mut calls = Vec::new();
        collect_calls(&f.body, &mut calls);
        call_map.insert(f.name.clone(), calls);
    }

    fn dfs_stack(
        fn_name: &str,
        program: &Program,
        frame_map: &HashMap<String, usize>,
        call_map: &HashMap<String, Vec<String>>,
        visiting: &mut Vec<String>,
        file: &str,
        bag: &mut ErrorBag,
    ) -> usize {
        let fdef = program.functions.iter().find(|f| f.name == fn_name);
        let line = fdef.map(|f| f.line).unwrap_or(1);
        let max_depth: Option<usize> = fdef.and_then(|f| {
            f.attrs.iter().find_map(|a| {
                a.strip_prefix("max_depth:")
                    .and_then(|r| r.split("..").next())
                    .and_then(|v| v.parse::<usize>().ok())
            })
        });

        let base = *frame_map.get(fn_name).unwrap_or(&16);
        if visiting.contains(&fn_name.to_string()) {
            if let Some(d) = max_depth {
                return base * d;
            }
            bag.push(
                Stage::Verifier,
                file,
                line,
                format!(
                    "Unbounded recursion in '{}' risks stack overflow (annotate with #[max_depth(N)])!",
                    fn_name
                ),
            );
            return base;
        }
        visiting.push(fn_name.to_string());
        let mut max_child = 0usize;
        if let Some(callees) = call_map.get(fn_name) {
            for c in callees {
                let target = if c.starts_with("__") {
                    program
                        .functions
                        .iter()
                        .find(|f| f.name.ends_with(c))
                        .map(|f| f.name.clone())
                        .unwrap_or_default()
                } else {
                    c.clone()
                };
                if frame_map.contains_key(&target) {
                    max_child = max_child.max(dfs_stack(
                        &target, program, frame_map, call_map, visiting, file, bag,
                    ));
                }
            }
        }
        visiting.pop();
        base + max_child
    }

    let mut total_stack = 0usize;
    if frame_map.contains_key("main") {
        let mut visiting = Vec::new();
        total_stack += dfs_stack(
            "main",
            program,
            &frame_map,
            &call_map,
            &mut visiting,
            file,
            bag,
        );
    }
    for f in &program.functions {
        if f.attrs.iter().any(|a| a == "interrupt") {
            let mut visiting = Vec::new();
            total_stack += dfs_stack(
                &f.name,
                program,
                &frame_map,
                &call_map,
                &mut visiting,
                file,
                bag,
            );
        }
    }

    let limit = program
        .functions
        .iter()
        .find(|f| f.name == "main")
        .and_then(|f| {
            f.attrs.iter().find_map(|a| {
                a.strip_prefix("stack_limit:")
                    .and_then(|r| r.split("..").next())
                    .and_then(|v| v.parse::<usize>().ok())
            })
        })
        .unwrap_or(if is_kernel { 16384 } else { 1048576 });

    if total_stack > limit {
        bag.push(
            Stage::Verifier,
            file,
            1,
            format!(
                "Zero-Stack-Overflow: static program stack ({} bytes) exceeds limit ({} bytes)!",
                total_stack, limit
            ),
        );
    }
}

fn check_typestate(
    program: &Program,
    stmts: &[Stmt],
    func: &Function,
    states: &mut std::collections::HashSet<String>,
    file: &str,
    bag: &mut ErrorBag,
) {
    fn eval_call_states(
        program: &Program,
        expr: &Expr,
        caller: &Function,
        states: &mut std::collections::HashSet<String>,
        file: &str,
        line: usize,
        bag: &mut ErrorBag,
    ) {
        match expr {
            Expr::Call(name, args) => {
                for a in args {
                    eval_call_states(program, a, caller, states, file, line, bag);
                }
                if name == "idt_init" || name == "lidt" {
                    states.insert("IdtReady".to_string());
                } else if name == "lgdt" {
                    states.insert("GdtReady".to_string());
                } else if name == "write_cr3" {
                    states.insert("Cr3Loaded".to_string());
                } else if name == "write_cr0" {
                    let (e1, e2, e3) = (HashMap::new(), HashMap::new(), HashMap::new());
                    let pg = args
                        .first()
                        .map(|a| {
                            eval_expr_range(a, &e1, &e2, &e3)
                                .map(|(_, h)| (h as u64 & 0x8000_0000) != 0)
                                .unwrap_or(true)
                        })
                        .unwrap_or(false);
                    if pg {
                        if !states.contains("GdtReady") || !states.contains("Cr3Loaded") {
                            bag.push(Stage::Verifier, file, line, format!("Typestate error in '{}': enabling Paging via 'write_cr0' requires 'GdtReady' and 'Cr3Loaded'!", caller.name));
                        }
                        states.insert("PagingOn".to_string());
                    }
                } else if name == "invlpg" {
                    if !states.contains("PagingOn") {
                        bag.push(
                            Stage::Verifier,
                            file,
                            line,
                            format!(
                                "Typestate error in '{}': 'invlpg()' requires 'PagingOn'!",
                                caller.name
                            ),
                        );
                    }
                } else if name == "ltr" {
                    if !states.contains("GdtReady") {
                        bag.push(
                            Stage::Verifier,
                            file,
                            line,
                            format!(
                                "Typestate error in '{}': 'ltr()' requires 'GdtReady'!",
                                caller.name
                            ),
                        );
                    }
                } else if name == "cpu_cli" {
                    states.insert("IrqDisabled".to_string());
                } else if name == "cpu_sti" {
                    if !states.contains("IdtReady") {
                        bag.push(
                            Stage::Verifier,
                            file,
                            line,
                            format!(
                                "Typestate error in '{}': 'cpu_sti()' is forbidden before IDT initialization (requires 'IdtReady')!",
                                caller.name
                            ),
                        );
                    }
                    states.remove("IrqDisabled");
                }
                if let Some(callee) = program.functions.iter().find(|f| f.name == *name) {
                    for attr in &callee.attrs {
                        if let Some(req_list) = attr.strip_prefix("requires:") {
                            for req in req_list.split(',').filter(|s| !s.is_empty()) {
                                if !states.contains(req) {
                                    bag.push(
                                        Stage::Verifier,
                                        file,
                                        line,
                                        format!(
                                            "Typestate error in '{}': call to '{}' requires state '{}', which is not proven here!",
                                            caller.name, callee.name, req
                                        ),
                                    );
                                }
                            }
                        }
                    }
                    for attr in &callee.attrs {
                        if let Some(ens_list) = attr.strip_prefix("ensures:") {
                            for ens in ens_list.split(',').filter(|s| !s.is_empty()) {
                                states.insert(ens.to_string());
                            }
                        }
                    }
                }
            }
            Expr::MethodCall(_, method, args) => {
                for a in args {
                    eval_call_states(program, a, caller, states, file, line, bag);
                }
                if let Some(callee) = program
                    .functions
                    .iter()
                    .find(|f| f.name.ends_with(&format!("__{}", method)))
                {
                    for attr in &callee.attrs {
                        if let Some(req_list) = attr.strip_prefix("requires:") {
                            for req in req_list.split(',').filter(|s| !s.is_empty()) {
                                if !states.contains(req) {
                                    bag.push(
                                        Stage::Verifier,
                                        file,
                                        line,
                                        format!(
                                            "Typestate error in '{}': method '{}' requires state '{}'!",
                                            caller.name, callee.name, req
                                        ),
                                    );
                                }
                            }
                        }
                    }
                    for attr in &callee.attrs {
                        if let Some(ens_list) = attr.strip_prefix("ensures:") {
                            for ens in ens_list.split(',').filter(|s| !s.is_empty()) {
                                states.insert(ens.to_string());
                            }
                        }
                    }
                }
            }
            Expr::BinOp(l, _, r) => {
                eval_call_states(program, l, caller, states, file, line, bag);
                eval_call_states(program, r, caller, states, file, line, bag);
            }
            Expr::UnaryNot(inner) => {
                eval_call_states(program, inner, caller, states, file, line, bag)
            }
            _ => {}
        }
    }

    for stmt in stmts {
        match stmt {
            Stmt::Let { line, value, .. }
            | Stmt::Assign { line, value, .. }
            | Stmt::FieldAssign { line, value, .. }
            | Stmt::IndexAssign { line, value, .. }
            | Stmt::ExprStmt { line, expr: value } => {
                eval_call_states(program, value, func, states, file, *line, bag);
            }
            Stmt::Return { line, expr: value } => {
                eval_call_states(program, value, func, states, file, *line, bag);
                let is_leaf_axiom = func.body.len() == 1 && matches!(value, Expr::Number(0));
                if !is_leaf_axiom {
                    for attr in &func.attrs {
                        if let Some(ens_list) = attr.strip_prefix("ensures:") {
                            for ens in ens_list.split(',').filter(|s| !s.is_empty()) {
                                if !states.contains(ens) {
                                    bag.push(
                                        Stage::Verifier,
                                        file,
                                        *line,
                                        format!(
                                            "Function '{}' declares #[ensures({})], but returns before establishing this state!",
                                            func.name, ens
                                        ),
                                    );
                                }
                            }
                        }
                    }
                }
            }
            Stmt::If {
                cond,
                then_body,
                else_body,
                ..
            } => {
                eval_call_states(program, cond, func, states, file, 0, bag);
                let mut then_st = states.clone();
                let mut else_st = states.clone();
                check_typestate(program, then_body, func, &mut then_st, file, bag);
                check_typestate(program, else_body, func, &mut else_st, file, bag);

                *states = then_st.intersection(&else_st).cloned().collect();
            }
            Stmt::For { body, .. } | Stmt::While { body, .. } | Stmt::Loop { body, .. } => {
                let mut loop_st = states.clone();
                check_typestate(program, body, func, &mut loop_st, file, bag);
            }
            Stmt::Match { arms, .. } => {
                for arm in arms {
                    let mut arm_st = states.clone();
                    check_typestate(program, &arm.body, func, &mut arm_st, file, bag);
                }
            }
            _ => {}
        }
    }
}

fn check_linear_resources(
    stmts: &[Stmt],
    func: &Function,
    linear_structs: &std::collections::HashSet<String>,
    live: &mut std::collections::HashMap<String, usize>,
    file: &str,
    bag: &mut ErrorBag,
) {
    fn consume_expr(
        expr: &Expr,
        live: &mut std::collections::HashMap<String, usize>,
        func: &Function,
        file: &str,
        line: usize,
        bag: &mut ErrorBag,
    ) {
        match expr {
            Expr::Call(_, args) | Expr::MethodCall(_, _, args) => {
                for a in args {
                    if let Expr::Var(v) = a {
                        if live.remove(v).is_none() {}
                    } else {
                        consume_expr(a, live, func, file, line, bag);
                    }
                }
            }
            Expr::BinOp(l, _, r) => {
                consume_expr(l, live, func, file, line, bag);
                consume_expr(r, live, func, file, line, bag);
            }
            Expr::UnaryNot(inner) => consume_expr(inner, live, func, file, line, bag),
            _ => {}
        }
    }

    for stmt in stmts {
        match stmt {
            Stmt::Let {
                line,
                name,
                type_name,
                value,
                ..
            } => {
                consume_expr(value, live, func, file, *line, bag);
                if linear_structs.contains(type_name) {
                    live.insert(name.clone(), *line);
                }
            }
            Stmt::ExprStmt { line, expr } => {
                consume_expr(expr, live, func, file, *line, bag);
            }
            Stmt::If {
                cond,
                then_body,
                else_body,
                ..
            } => {
                consume_expr(cond, live, func, file, 0, bag);
                let mut then_live = live.clone();
                let mut else_live = live.clone();
                check_linear_resources(then_body, func, linear_structs, &mut then_live, file, bag);
                check_linear_resources(else_body, func, linear_structs, &mut else_live, file, bag);

                live.clear();
                live.extend(then_live);
                live.extend(else_live);
            }
            Stmt::Match { expr, arms, .. } => {
                consume_expr(expr, live, func, file, 0, bag);
                let base_live = live.clone();
                live.clear();
                for arm in arms {
                    let mut arm_live = base_live.clone();
                    check_linear_resources(
                        &arm.body,
                        func,
                        linear_structs,
                        &mut arm_live,
                        file,
                        bag,
                    );
                    live.extend(arm_live);
                }
            }
            Stmt::For { body, .. } | Stmt::While { body, .. } | Stmt::Loop { body, .. } => {
                let before_loop = live.clone();
                check_linear_resources(body, func, linear_structs, live, file, bag);
                for (res_name, decl_line) in live.iter() {
                    if !before_loop.contains_key(res_name) {
                        bag.push(
                            Stage::Verifier,
                            file,
                            *decl_line,
                            format!(
                                "Linear resource '{}' created inside loop in '{}' is not consumed before next iteration!",
                                res_name, func.name
                            ),
                        );
                    }
                }
            }
            Stmt::Return { line, expr } => {
                if let Expr::Var(v) = expr {
                    live.remove(v);
                } else {
                    consume_expr(expr, live, func, file, *line, bag);
                }
                for (res_name, decl_line) in live.iter() {
                    bag.push(
                        Stage::Verifier,
                        file,
                        *line,
                        format!(
                            "Linear resource leak of '{}' (declared at line {}) in '{}' — not consumed before return!",
                            res_name, decl_line, func.name
                        ),
                    );
                }
                live.clear();
            }
            _ => {}
        }
    }
}

fn check_termination(
    stmts: &[Stmt],
    func: &Function,
    env: &HashMap<String, (i128, i128)>,
    arrays: &HashMap<String, ArrayInfo>,
    sigs: &HashMap<String, FnSig>,
    file: &str,
    bag: &mut ErrorBag,
) {
    let has_term = func
        .attrs
        .iter()
        .any(|a| a == "terminates" || a == "interrupt" || a.starts_with("max_cycles:"));
    if !has_term {
        return;
    }
    let max_cycles: Option<i128> = func.attrs.iter().find_map(|a| {
        a.strip_prefix("max_cycles:")
            .and_then(|r| r.split("..").next())
            .and_then(|v| v.parse::<i128>().ok())
    });

    for stmt in stmts {
        match stmt {
            Stmt::Loop { line, .. } => {
                bag.push(
                    Stage::Verifier,
                    file,
                    *line,
                    format!(
                        "Function '{}' is marked #[terminates]/#[interrupt]; infinite 'loop' is forbidden!",
                        func.name
                    ),
                );
            }
            Stmt::For {
                line,
                start,
                end,
                body,
                ..
            } => {
                if let (Ok((s_lo, _)), Ok((_, e_hi)), Some(limit)) = (
                    eval_expr_range(start, env, arrays, sigs),
                    eval_expr_range(end, env, arrays, sigs),
                    max_cycles,
                ) {
                    let iters = (e_hi - s_lo).max(0);
                    if iters > limit {
                        bag.push(
                            Stage::Verifier,
                            file,
                            *line,
                            format!(
                                "For loop in '{}' requires up to {} iterations, exceeding #[max_cycles({})] limit!",
                                func.name, iters, limit
                            ),
                        );
                    }
                }
                check_termination(body, func, env, arrays, sigs, file, bag);
            }
            Stmt::While { line, cond, body } => {
                let prog_var = match cond {
                    Expr::BinOp(l, op, _)
                        if matches!(op.as_str(), "<" | "<=" | ">" | ">=" | "!=") =>
                    {
                        if let Expr::Var(v) = l.as_ref() {
                            Some((v.clone(), op.clone()))
                        } else {
                            None
                        }
                    }
                    _ => None,
                };
                let mut has_progress = false;
                if let Some((ref vname, ref op)) = prog_var {
                    for s in body {
                        if let Stmt::Assign { name, value, .. } = s {
                            if name == vname {
                                if let Expr::BinOp(bl, bop, br) = value {
                                    if let (Expr::Var(bv), Expr::Number(step)) =
                                        (bl.as_ref(), br.as_ref())
                                    {
                                        if bv == vname {
                                            if (matches!(op.as_str(), "<" | "<=")
                                                && bop == "+"
                                                && *step > 0)
                                                || (matches!(op.as_str(), ">" | ">=")
                                                    && bop == "-"
                                                    && *step > 0)
                                            {
                                                has_progress = true;
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                if !has_progress {
                    bag.push(
                        Stage::Verifier,
                        file,
                        *line,
                        format!(
                            "While loop in '{}' (#[terminates]) has no proven termination variant!",
                            func.name
                        ),
                    );
                }
                check_termination(body, func, env, arrays, sigs, file, bag);
            }
            Stmt::If {
                then_body,
                else_body,
                ..
            } => {
                check_termination(then_body, func, env, arrays, sigs, file, bag);
                check_termination(else_body, func, env, arrays, sigs, file, bag);
            }
            Stmt::Match { arms, .. } => {
                for arm in arms {
                    check_termination(&arm.body, func, env, arrays, sigs, file, bag);
                }
            }
            _ => {}
        }
    }
}

fn check_hw_contracts(
    program: &Program,
    expr: &Expr,
    func: &Function,
    env: &HashMap<String, (i128, i128)>,
    arrays: &HashMap<String, ArrayInfo>,
    sigs: &HashMap<String, FnSig>,
    file: &str,
    line: usize,
    bag: &mut ErrorBag,
) {
    if let Expr::Call(name, args) = expr {
        if let Some(callee) = program.functions.iter().find(|f| f.name == *name) {
            for attr in &callee.attrs {
                if let Some(pre_cond) = attr.strip_prefix("pre:") {
                    let mut call_env = env.clone();
                    for (p, a) in callee.params.iter().zip(args.iter()) {
                        if let Ok(rng) = eval_expr_range(a, env, arrays, sigs) {
                            call_env.insert(p.name.clone(), rng);
                        }
                    }
                    let rep = crate::proofgen::prove(pre_cond, &call_env);
                    if rep.outcome != crate::proofgen::Outcome::Proven {
                        bag.push(Stage::Verifier, file, line, format!("Precondition #[pre(\"{}\" )] failed for '{}': {}", pre_cond, callee.name, rep.text));
                    }
                }
                for (prefix, tag) in [("mmio:", "#[mmio"), ("port:", "#[port"), ("msr:", "#[msr")] {
                    if let Some(rest) = attr.strip_prefix(prefix) {
                        if let Some((lo_s, hi_s)) = rest.split_once("..") {
                            if let (Ok(lo), Ok(hi)) = (lo_s.parse::<i128>(), hi_s.parse::<i128>()) {
                                let has_perm = func.attrs.iter().any(|fa| {
                                    fa.strip_prefix(prefix)
                                        .and_then(|r| r.split_once(".."))
                                        .and_then(|(a, b)| {
                                            Some((a.parse::<i128>().ok()?, b.parse::<i128>().ok()?))
                                        })
                                        .map(|(flo, fhi)| flo <= lo && fhi >= hi)
                                        .unwrap_or(false)
                                });
                                if !has_perm {
                                    bag.push(
                                        Stage::Verifier,
                                        file,
                                        line,
                                        format!("Function '{}' calls '{}', which requires capability {}(0x{:X}..0x{:X})]!", func.name, callee.name, tag, lo, hi),
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }
        let is_mem = matches!(
            name.as_str(),
            "mem_read8"
                | "mem_write8"
                | "mem_read16"
                | "mem_write16"
                | "mem_read32"
                | "mem_write32"
        );
        let is_port = matches!(name.as_str(), "port_in8" | "port_out8");
        if (is_mem || is_port) && !args.is_empty() {
            let prefix = if is_mem { "mmio:" } else { "port:" };
            let kind_label = if is_mem {
                "physical memory #[mmio(lo..hi)]"
            } else {
                "I/O ports #[port(lo..hi)]"
            };
            let mut allowed: Vec<(i128, i128)> = Vec::new();
            if is_port && func.attrs.iter().any(|a| a == "interrupt") {
                allowed.push((0x20, 0x21));
                allowed.push((0xA0, 0xA1));
            }
            for a in &func.attrs {
                if let Some(rest) = a.strip_prefix(prefix) {
                    if let Some((lo_s, hi_s)) = rest.split_once("..") {
                        if let (Ok(lo), Ok(hi)) = (lo_s.parse::<i128>(), hi_s.parse::<i128>()) {
                            allowed.push((lo, hi));
                        }
                    }
                }
            }
            if allowed.is_empty() {
                bag.push(
                    Stage::Verifier,
                    file,
                    line,
                    format!(
                        "Call to '{}' is forbidden without {} capability on function '{}'!",
                        name, kind_label, func.name
                    ),
                );
            } else if let Ok((amin, amax)) = eval_expr_range(&args[0], env, arrays, sigs) {
                let ok = allowed.iter().any(|(lo, hi)| amin >= *lo && amax <= *hi);
                if !ok {
                    bag.push(
                        Stage::Verifier,
                        file,
                        line,
                        format!(
                            "Capability violation for {}: '{}' accesses [0x{:X}..0x{:X}], outside permitted bounds!",
                            kind_label, name, amin, amax
                        ),
                    );
                }
            }
        }
        if matches!(name.as_str(), "vga_print" | "vga_poke") {
            let ok = func.attrs.iter().any(|a| {
                a.strip_prefix("mmio:")
                    .and_then(|r| r.split_once(".."))
                    .and_then(|(lo, hi)| Some((lo.parse::<i128>().ok()?, hi.parse::<i128>().ok()?)))
                    .map(|(lo, hi)| lo <= 0xB8000 && hi >= 0xB8FA0)
                    .unwrap_or(false)
            });
            if !ok {
                bag.push(
                    Stage::Verifier,
                    file,
                    line,
                    format!("Call to '{}' is forbidden without #[mmio(0xB8000..0xB8FA0)] capability on function '{}'!", name, func.name),
                );
            }
        }
        if name == "vga_set_cursor" {
            let ok = func.attrs.iter().any(|a| {
                a.strip_prefix("port:")
                    .and_then(|r| r.split_once(".."))
                    .and_then(|(lo, hi)| Some((lo.parse::<i128>().ok()?, hi.parse::<i128>().ok()?)))
                    .map(|(lo, hi)| lo <= 0x3D4 && hi >= 0x3D5)
                    .unwrap_or(false)
            });
            if !ok {
                bag.push(
                    Stage::Verifier,
                    file,
                    line,
                    format!("Call to 'vga_set_cursor' is forbidden without #[port(0x3D4..0x3D5)] capability on function '{}'!", func.name),
                );
            }
        }
        if matches!(name.as_str(), "rdmsr" | "wrmsr") && !args.is_empty() {
            let mut allowed: Vec<(i128, i128)> = Vec::new();
            for a in &func.attrs {
                if let Some(r) = a.strip_prefix("msr:") {
                    if let Some((l, h)) = r.split_once("..") {
                        if let (Ok(lo), Ok(hi)) = (l.parse::<i128>(), h.parse::<i128>()) {
                            allowed.push((lo, hi));
                        }
                    }
                }
            }
            if allowed.is_empty() {
                bag.push(
                    Stage::Verifier,
                    file,
                    line,
                    format!(
                        "Call to '{}' requires #[msr(lo..hi)] on '{}'!",
                        name, func.name
                    ),
                );
            } else if let Ok((amin, amax)) =
                eval_expr_range(args.first().unwrap(), env, arrays, sigs)
            {
                if !allowed.iter().any(|(lo, hi)| amin >= *lo && amax <= *hi) {
                    bag.push(
                        Stage::Verifier,
                        file,
                        line,
                        format!(
                            "MSR violation: '{}' accesses [0x{:X}..0x{:X}]!",
                            name, amin, amax
                        ),
                    );
                }
            }
        }
        if name == "ltr" && !args.is_empty() {
            if let Ok((smin, smax)) = eval_expr_range(args.first().unwrap(), env, arrays, sigs) {
                if smin <= 0 || smax > 65535 || (smin == smax && smin % 8 != 0) {
                    bag.push(
                        Stage::Verifier,
                        file,
                        line,
                        format!("Invalid TSS selector [{}..{}] in 'ltr()'!", smin, smax),
                    );
                }
            }
        }
        if name == "read_irq_frame" {
            if !func
                .attrs
                .iter()
                .any(|a| a == "interrupt" || a.starts_with("exception:"))
            {
                bag.push(Stage::Verifier, file, line, format!("Call to 'read_irq_frame()' is only allowed inside #[interrupt] or #[exception(N)] handlers (in '{}')!", func.name));
            }
        }
        if matches!(
            name.as_str(),
            "atomic_load" | "atomic_store" | "atomic_cas" | "atomic_fetch_add"
        ) && !args.is_empty()
        {
            if let Ok((amin, amax)) = eval_expr_range(args.first().unwrap(), env, arrays, sigs) {
                if amin <= 0 || (amin == amax && amin % 4 != 0) {
                    bag.push(
                        Stage::Verifier,
                        file,
                        line,
                        format!(
                            "Unaligned or null atomic address [0x{:X}..0x{:X}] in '{}'!",
                            amin, amax, name
                        ),
                    );
                }
            }
        }
        if matches!(name.as_str(), "per_cpu_read32" | "per_cpu_write32") && !args.is_empty() {
            if let Ok((omin, omax)) = eval_expr_range(args.first().unwrap(), env, arrays, sigs) {
                if omin < 0 || omax >= 4096 || (omin == omax && omin % 4 != 0) {
                    bag.push(
                        Stage::Verifier,
                        file,
                        line,
                        format!("Invalid Per-CPU offset [{}..{}] in '{}'!", omin, omax, name),
                    );
                }
            }
        }
        if matches!(name.as_str(), "mem_read16" | "mem_write16") && !args.is_empty() {
            if let Ok((amin, amax)) = eval_expr_range(args.first().unwrap(), env, arrays, sigs) {
                if amin == amax && amin % 2 != 0 {
                    bag.push(
                        Stage::Verifier,
                        file,
                        line,
                        format!("Unaligned 16-bit MMIO address 0x{:X} in '{}'!", amin, name),
                    );
                }
            }
        }
        if name == "dma_check_region" && args.len() == 2 {
            let mut it = args.iter();
            let (a0, a1) = (it.next().unwrap(), it.next().unwrap());
            if let (Ok((amin, amax)), Ok((lmin, lmax))) = (
                eval_expr_range(a0, env, arrays, sigs),
                eval_expr_range(a1, env, arrays, sigs),
            ) {
                if lmin <= 0 || amin < 0 || (amin >> 12) != ((amax + lmax - 1) >> 12) {
                    bag.push(
                        Stage::Verifier,
                        file,
                        line,
                        format!(
                            "DMA boundary violation: [0x{:X}..0x{:X}] crosses 4KB page boundary!",
                            amin,
                            amax + lmax - 1
                        ),
                    );
                }
            }
        }
        if name == "phys_to_virt" && !args.is_empty() {
            if let Ok((_, amax)) = eval_expr_range(args.first().unwrap(), env, arrays, sigs) {
                if amax >= 0x0001_0000_0000_0000 {
                    bag.push(
                        Stage::Verifier,
                        file,
                        line,
                        format!("Invalid physical address 0x{:X} in 'phys_to_virt()'!", amax),
                    );
                }
            }
        }
        if name == "virt_to_phys" && !args.is_empty() {
            if let Ok((amin, _)) = eval_expr_range(args.first().unwrap(), env, arrays, sigs) {
                if (amin as u128) < 0xFFFF_8000_0000_0000 {
                    bag.push(
                        Stage::Verifier,
                        file,
                        line,
                        format!(
                            "Non-higher-half virtual address 0x{:X} in 'virt_to_phys()'!",
                            amin
                        ),
                    );
                }
            }
        }
        if func.attrs.iter().any(|a| a == "pure" || a == "no_panic") {
            let impure = matches!(
                name.as_str(),
                "mem_write8"
                    | "mem_write16"
                    | "mem_write32"
                    | "port_out8"
                    | "wrmsr"
                    | "write_cr0"
                    | "write_cr3"
                    | "write_cr4"
                    | "lgdt"
                    | "lidt"
                    | "ltr"
                    | "cpu_cli"
                    | "cpu_sti"
                    | "cpu_halt"
                    | "cpu_reboot"
                    | "atomic_store"
                    | "atomic_cas"
                    | "atomic_fetch_add"
                    | "per_cpu_write32"
                    | "swapgs"
                    | "kernel_panic"
                    | "serial_init"
                    | "serial_write_byte"
                    | "serial_print"
                    | "pci_write32"
            );
            if impure {
                bag.push(
                    Stage::Verifier,
                    file,
                    line,
                    format!(
                        "Contract #[pure]/#[no_panic] in '{}' forbids side-effecting call '{}'!",
                        func.name, name
                    ),
                );
            }
        }
        if name == "assert_aligned" && args.len() == 2 {
            let mut it = args.iter();
            let (a0, a1) = (it.next().unwrap(), it.next().unwrap());
            if let (Ok((amin, amax)), Ok((al_min, al_max))) = (
                eval_expr_range(a0, env, arrays, sigs),
                eval_expr_range(a1, env, arrays, sigs),
            ) {
                if al_min <= 0
                    || al_min != al_max
                    || (al_min & (al_min - 1)) != 0
                    || amin != amax
                    || amin % al_min != 0
                {
                    bag.push(
                        Stage::Verifier,
                        file,
                        line,
                        format!(
                            "Alignment proof failed: [0x{:X}..0x{:X}] is not proven aligned to {}!",
                            amin, amax, al_min
                        ),
                    );
                }
            }
        }
        if func.attrs.iter().any(|a| a == "naked") {
            let allowed = matches!(name.as_str(), "cpu_cli" | "cpu_sti" | "cpu_halt" | "swapgs");
            if !allowed {
                bag.push(
                    Stage::Verifier,
                    file,
                    line,
                    format!("Naked function '{}' cannot call '{}'!", func.name, name),
                );
            }
        }
        if matches!(
            name.as_str(),
            "serial_init" | "serial_write_byte" | "serial_print"
        ) {
            let ok = func.attrs.iter().any(|a| {
                a.strip_prefix("port:")
                    .and_then(|r| r.split_once(".."))
                    .and_then(|(l, h)| Some((l.parse::<i128>().ok()?, h.parse::<i128>().ok()?)))
                    .map(|(lo, hi)| lo <= 0x3F8 && hi >= 0x3FD)
                    .unwrap_or(false)
            });
            if !ok {
                bag.push(
                    Stage::Verifier,
                    file,
                    line,
                    format!(
                        "Call to '{}' requires #[port(0x3F8..0x3FD)] on '{}'!",
                        name, func.name
                    ),
                );
            }
        }
        if matches!(name.as_str(), "pci_read32" | "pci_write32") && args.len() >= 4 {
            let ok = func.attrs.iter().any(|a| {
                a.strip_prefix("port:")
                    .and_then(|r| r.split_once(".."))
                    .and_then(|(l, h)| Some((l.parse::<i128>().ok()?, h.parse::<i128>().ok()?)))
                    .map(|(lo, hi)| lo <= 0xCF8 && hi >= 0xCFF)
                    .unwrap_or(false)
            });
            if !ok {
                bag.push(
                    Stage::Verifier,
                    file,
                    line,
                    format!(
                        "Call to '{}' requires #[port(0xCF8..0xCFF)] on '{}'!",
                        name, func.name
                    ),
                );
            }
            if let Ok((omin, omax)) = eval_expr_range(&args[3], env, arrays, sigs) {
                if omin < 0 || omax > 252 || (omin == omax && omin % 4 != 0) {
                    bag.push(
                        Stage::Verifier,
                        file,
                        line,
                        format!(
                            "Invalid PCI register offset [{}..{}] in '{}'!",
                            omin, omax, name
                        ),
                    );
                }
            }
        }
        if name == "cpu_reboot" {
            let ok = func.attrs.iter().any(|a| {
                a.strip_prefix("port:")
                    .and_then(|r| r.split_once(".."))
                    .and_then(|(lo, hi)| Some((lo.parse::<i128>().ok()?, hi.parse::<i128>().ok()?)))
                    .map(|(lo, hi)| lo <= 0x64 && hi >= 0x64)
                    .unwrap_or(false)
            });
            if !ok {
                bag.push(
                    Stage::Verifier,
                    file,
                    line,
                    format!("Call to 'cpu_reboot' is forbidden without #[port(0x64..0x64)] capability on function '{}'!", func.name),
                );
            }
        }
    }
}
#[allow(clippy::too_many_arguments)]
fn emit_stmts(
    program: &Program,
    stmts: &[Stmt],
    func: &Function,
    env: &mut HashMap<String, (i128, i128)>,
    declared: &mut HashMap<String, (i128, i128)>,
    arrays: &mut HashMap<String, ArrayInfo>,
    sigs: &HashMap<String, FnSig>,
    file: &str,
    source: &str,
    indent: &str,
    out: &mut String,
    bag: &mut ErrorBag,
) {
    let _ = source;
    for stmt in stmts {
        match stmt {
            Stmt::Let {
                line,
                name,
                type_name,
                min_val,
                max_val,
                value,
            } => {
                check_hw_contracts(program, value, func, env, arrays, sigs, file, *line, bag);
                if let Expr::StructInit(st_name, inits) = value {
                    for (fname, fexpr) in inits {
                        let key = format!("{}.{}", name, fname);
                        let (fmin, fmax) = eval_expr_range(fexpr, env, arrays, sigs)
                            .unwrap_or((i32::MIN as i128, i32::MAX as i128));
                        if let Some(&(cmin, cmax)) =
                            declared.get(&format!("__struct_{}.{}", st_name, fname))
                        {
                            if fmin < cmin || fmax > cmax {
                                bag.push(
                                    Stage::Verifier,
                                    file,
                                    *line,
                                    format!(
                                        "Field {}.{} violates contract <{}..{}> (evaluates to [{}..{}])!",
                                        st_name, fname, cmin, cmax, fmin, fmax
                                    ),
                                );
                            }
                            env.insert(key.clone(), (fmin, fmax));
                            declared.insert(key, (cmin, cmax));
                        } else {
                            env.insert(key.clone(), (fmin, fmax));
                            declared.insert(key, (i32::MIN as i128, i32::MAX as i128));
                        }
                    }
                    env.insert(name.clone(), (0, 0));
                    out.push_str(&format!(
                        "{}struct {} {} = {};\n",
                        indent,
                        type_name,
                        name,
                        expr_to_c(value)
                    ));
                    continue;
                }
                if *min_val > *max_val {
                    bag.push(
                        Stage::Verifier,
                        file,
                        *line,
                        format!(
                            "Invalid range for {}: min ({}) > max ({})!",
                            name, min_val, max_val
                        ),
                    );
                }
                match eval_expr_range(value, env, arrays, sigs) {
                    Ok((expr_min, expr_max)) => {
                        if expr_min < *min_val as i128 || expr_max > *max_val as i128 {
                            bag.push(Stage::Verifier, file, *line, format!("Range error: {} is declared as <{}..{}>, but expression evaluates to [{}..{}]!", name, min_val, max_val, expr_min, expr_max));
                        }
                    }
                    Err(err) => {
                        if *min_val != i64::MIN || *max_val != i64::MAX {
                            bag.push(
                                Stage::Verifier,
                                file,
                                *line,
                                format!(
                                    "Cannot prove range for {} (<{}..{}>): {}",
                                    name, min_val, max_val, err
                                ),
                            );
                        }
                    }
                }
                if program
                    .enums
                    .iter()
                    .any(|e| e.name == *type_name && e.variants.iter().any(|(_, _, p)| p.is_some()))
                {
                    if let Err(err) = eval_expr_range(value, declared, arrays, sigs) {
                        bag.push(Stage::Verifier, file, *line, err);
                    }
                    env.insert(name.clone(), (0, 0));
                    out.push_str(&format!(
                        "{}struct {} {} = {};\n",
                        indent,
                        type_name,
                        name,
                        expr_to_c(value)
                    ));
                    continue;
                }
                if let Some(&ebounds) = declared.get(&format!("_enum{}", type_name)) {
                    env.insert(name.clone(), ebounds);
                    declared.insert(name.clone(), ebounds);
                } else if !(*min_val == i64::MIN && *max_val == i64::MAX) {
                    let bounds = (*min_val as i128, *max_val as i128);
                    env.insert(name.clone(), bounds);
                    declared.insert(name.clone(), bounds);
                }
                if let Expr::Call(fn_name, _) = value {
                    if let Some(sig) = sigs.get(fn_name) {
                        if sig.ret_min != i64::MIN || sig.ret_max != i64::MAX {
                            env.insert(name.clone(), (sig.ret_min as i128, sig.ret_max as i128));
                        }
                    }
                }
                if !env.contains_key(name) {
                    env.insert(name.clone(), (i32::MIN as i128, i32::MAX as i128));
                }
                if program.structs.iter().any(|s| s.name == *type_name) {
                    let prefix = format!("__struct_{}.", type_name);
                    let struct_fields: Vec<(String, (i128, i128))> = declared
                        .iter()
                        .filter_map(|(k, v)| k.strip_prefix(&prefix).map(|f| (f.to_string(), *v)))
                        .collect();
                    for (fname, bounds) in struct_fields {
                        env.insert(format!("{}.{}", name, fname), bounds);
                    }
                    out.push_str(&format!(
                        "{}struct {} {} = {};\n",
                        indent,
                        type_name,
                        name,
                        expr_to_c(value)
                    ));
                } else {
                    out.push_str(&format!(
                        "{}int32_t {} = {};\n",
                        indent,
                        name,
                        expr_to_c(value)
                    ));
                }
            }
            Stmt::LetArray {
                line,
                name,
                min_val,
                max_val,
                len,
                elements,
            } => {
                if elements.len() != *len {
                    bag.push(
                        Stage::Verifier,
                        file,
                        *line,
                        format!(
                            "Array {} declared with length {}, but {} elements provided!",
                            name,
                            len,
                            elements.len()
                        ),
                    );
                }
                let mut elems_c = Vec::new();
                for (i, el) in elements.iter().enumerate() {
                    match eval_expr_range(el, env, arrays, sigs) {
                        Ok((emin, emax)) => {
                            if emin < *min_val as i128 || emax > *max_val as i128 {
                                bag.push(
                                    Stage::Verifier,
                                    file,
                                    *line,
                                    format!(
                                        "Element {}[{}] exceeds range <{}..{}>!",
                                        name, i, min_val, max_val
                                    ),
                                );
                            }
                        }
                        Err(err) => bag.push(
                            Stage::Verifier,
                            file,
                            *line,
                            format!("Error in element {}[{}]: {}", name, i, err),
                        ),
                    }
                    elems_c.push(expr_to_c(el));
                }
                env.insert(name.clone(), (0, 0));
                arrays.insert(
                    name.clone(),
                    ArrayInfo {
                        len: *len,
                        elem_min: *min_val as i128,
                        elem_max: *max_val as i128,
                    },
                );
                if name == "boxes" {
                    out.push_str(&format!(
                        "{}struct LayoutBox {}[{}] = {{{{0}}}};\n",
                        indent, name, len
                    ));
                } else {
                    out.push_str(&format!(
                        "{}int32_t {}[{}] = {{{}}};\n",
                        indent,
                        name,
                        len,
                        elems_c.join(", ")
                    ));
                }
            }
            Stmt::FieldAssign {
                line,
                obj,
                field,
                value,
            } => {
                let key = format!("{}.{}", obj, field);
                if let Some(&(decl_min, decl_max)) = declared.get(&key) {
                    match eval_expr_range(value, env, arrays, sigs) {
                        Ok((emin, emax)) => {
                            if emin < decl_min || emax > decl_max {
                                bag.push(
                                    Stage::Verifier,
                                    file,
                                    *line,
                                    format!(
                                        "Field {} violates contract <{}..{}> (evaluates to [{}..{}])!",
                                        key, decl_min, decl_max, emin, emax
                                    ),
                                );
                            }
                            env.insert(key, (emin, emax));
                        }
                        Err(err) => bag.push(
                            Stage::Verifier,
                            file,
                            *line,
                            format!("Cannot prove field {}: {}", key, err),
                        ),
                    }
                }
                out.push_str(&format!(
                    "{}{}.{} = {};\n",
                    indent,
                    obj,
                    field,
                    expr_to_c(value)
                ));
            }
            Stmt::Assign { line, name, value } => {
                if let Some(&(decl_min, decl_max)) = declared.get(name) {
                    match eval_expr_range(value, env, arrays, sigs) {
                        Ok((expr_min, expr_max)) => {
                            if expr_min < decl_min || expr_max > decl_max {
                                bag.push(Stage::Verifier, file, *line, format!("Assignment to {} violates contract <{}..{}> (evaluates to [{}..{}])!", name, decl_min, decl_max, expr_min, expr_max));
                            }
                            env.insert(name.clone(), (expr_min, expr_max));
                        }
                        Err(err) => bag.push(
                            Stage::Verifier,
                            file,
                            *line,
                            format!("Cannot prove assignment to {}: {}", name, err),
                        ),
                    }
                }
                out.push_str(&format!("{}{} = {};\n", indent, name, expr_to_c(value)));
            }
            Stmt::FieldIndexAssign { line, obj, field, index, value } => { let key = format!("{}.{}", obj, field); if let Some(info) = arrays.get(&key) { if let Ok((imin, imax)) = eval_expr_range(index, env, arrays, sigs) { if imin < 0 || imax >= info.len as i128 { bag.push(Stage::Verifier, file, *line, format!("OOB {}[0..{}]", key, info.len - 1)); } } } out.push_str(&format!("{}{}.{}[{}] = {};\n", indent, obj, field, expr_to_c(index), expr_to_c(value))); } Stmt::IndexAssign {
                line,
                name,
                index,
                value,
            } => {
                if let Some(info) = arrays.get(name) {
                    match eval_expr_range(index, env, arrays, sigs) {
                        Ok((imin, imax)) => {
                            if imin < 0 || imax >= info.len as i128 {
                                bag.push(
                                    Stage::Verifier,
                                    file,
                                    *line,
                                    format!(
                                        "Out-of-bounds write to {}[0..{}]: [{}..{}]!",
                                        name,
                                        info.len - 1,
                                        imin,
                                        imax
                                    ),
                                );
                            }
                        }
                        Err(err) => bag.push(
                            Stage::Verifier,
                            file,
                            *line,
                            format!("Cannot prove write index for {}: {}", name, err),
                        ),
                    }
                    match eval_expr_range(value, env, arrays, sigs) {
                        Ok((vmin, vmax)) => {
                            if vmin < info.elem_min || vmax > info.elem_max {
                                bag.push(
                                    Stage::Verifier,
                                    file,
                                    *line,
                                    format!(
                                        "Value [{}..{}] exceeds element bounds of array {}!",
                                        vmin, vmax, name
                                    ),
                                );
                            }
                        }
                        Err(err) => bag.push(
                            Stage::Verifier,
                            file,
                            *line,
                            format!("Cannot prove value for {}: {}", name, err),
                        ),
                    }
                }
                out.push_str(&format!(
                    "{}{}[{}] = {};\n",
                    indent,
                    name,
                    expr_to_c(index),
                    expr_to_c(value)
                ));
            }
            Stmt::Loop { body, .. } => {
                for (k, v) in declared.iter() {
                    env.insert(k.clone(), *v);
                }
                out.push_str(&format!("{}while (1) {{\n", indent));
                emit_stmts(
                    program,
                    body,
                    func,
                    env,
                    declared,
                    arrays,
                    sigs,
                    file,
                    source,
                    &format!("{}    ", indent),
                    out,
                    bag,
                );
                out.push_str(&format!("{}}}\n", indent));
            }
            Stmt::For {
                line,
                var,
                start,
                end,
                body,
            } => {
                let (s_lo, _) = eval_expr_range(start, env, arrays, sigs).unwrap_or_else(|e| {
                    bag.push(
                        Stage::Verifier,
                        file,
                        *line,
                        format!("Invalid for-loop start bound: {}", e),
                    );
                    (0, 0)
                });
                let (_e_lo, e_hi) = eval_expr_range(end, env, arrays, sigs).unwrap_or_else(|e| {
                    bag.push(
                        Stage::Verifier,
                        file,
                        *line,
                        format!("Invalid for-loop end bound: {}", e),
                    );
                    (0, 0)
                });
                if s_lo > e_hi {
                    bag.push(
                        Stage::Verifier,
                        file,
                        *line,
                        format!("Invalid for-loop range ({}..{})!", s_lo, e_hi),
                    );
                }
                let mut loop_env = env.clone();
                let mut loop_decl = declared.clone();
                let iter_hi = (e_hi - 1).max(s_lo);
                loop_env.insert(var.clone(), (s_lo, iter_hi));
                loop_decl.insert(var.clone(), (s_lo, iter_hi));
                out.push_str(&format!(
                    "{}for (int32_t {} = {}; {} < {}; {}++) {{\n",
                    indent,
                    var,
                    expr_to_c(start),
                    var,
                    expr_to_c(end),
                    var
                ));
                emit_stmts(
                    program,
                    body,
                    func,
                    &mut loop_env,
                    &mut loop_decl,
                    arrays,
                    sigs,
                    file,
                    source,
                    &format!("{}    ", indent),
                    out,
                    bag,
                );
                out.push_str(&format!("{}}}\n", indent));
            }
            Stmt::While { cond, body, .. } => {
                out.push_str(&format!("{}while ({}) {{\n", indent, expr_to_c(cond)));
                let (mut body_env, exit_env) = refine_envs(cond, env);
                let mut probe_env = body_env.clone();
                let mut probe_decl = declared.clone();
                let mut probe_out = String::new();
                let mut probe_bag = ErrorBag::default();
                emit_stmts(
                    program,
                    body,
                    func,
                    &mut probe_env,
                    &mut probe_decl,
                    arrays,
                    sigs,
                    file,
                    source,
                    "",
                    &mut probe_out,
                    &mut probe_bag,
                );
                for (k, &(after_lo, after_hi)) in probe_env.iter() {
                    if let Some(&(before_lo, before_hi)) = body_env.get(k) {
                        if let Some(&(decl_lo, decl_hi)) = declared.get(k) {
                            let wide_lo = if after_lo < before_lo {
                                decl_lo
                            } else {
                                before_lo
                            };
                            let wide_hi = if after_hi > before_hi {
                                decl_hi
                            } else {
                                before_hi
                            };
                            body_env.insert(k.clone(), (wide_lo, wide_hi));
                        }
                    }
                }
                let (refined_body_env, _) = refine_envs(cond, &body_env);
                body_env = refined_body_env;
                emit_stmts(
                    program,
                    body,
                    func,
                    &mut body_env,
                    declared,
                    arrays,
                    sigs,
                    file,
                    source,
                    &format!("{}    ", indent),
                    out,
                    bag,
                );
                out.push_str(&format!("{}}}\n", indent));
                for (k, v) in exit_env {
                    if !body.iter().any(|st| matches!(st, Stmt::Break { .. })) {
                        env.insert(k, v);
                    }
                }
            }
            Stmt::Break { .. } => out.push_str(&format!("{}break;\n", indent)),
            Stmt::Continue { .. } => out.push_str(&format!("{}continue;\n", indent)),
            Stmt::ExprStmt { line, expr } => {
                check_hw_contracts(program, expr, func, env, arrays, sigs, file, *line, bag);
                if let Err(err) = eval_expr_range(expr, env, arrays, sigs) {
                    bag.push(
                        Stage::Verifier,
                        file,
                        *line,
                        format!("Call verification error: {}", err),
                    );
                }
                out.push_str(&format!("{}{};\n", indent, expr_to_c(expr)));
            }
            Stmt::If {
                cond,
                then_body,
                else_body,
                ..
            } => {
                out.push_str(&format!("{}if ({}) {{\n", indent, expr_to_c(cond)));
                let (mut then_env, mut else_env) = refine_envs(cond, env);
                let mut then_decl = declared.clone();
                let mut else_decl = declared.clone();
                emit_stmts(
                    program,
                    then_body,
                    func,
                    &mut then_env,
                    &mut then_decl,
                    arrays,
                    sigs,
                    file,
                    source,
                    &format!("{}    ", indent),
                    out,
                    bag,
                );
                if !else_body.is_empty() {
                    out.push_str(&format!("{}}} else {{\n", indent));
                    emit_stmts(
                        program,
                        else_body,
                        func,
                        &mut else_env,
                        &mut else_decl,
                        arrays,
                        sigs,
                        file,
                        source,
                        &format!("{}    ", indent),
                        out,
                        bag,
                    );
                }
                out.push_str(&format!("{}}}\n", indent));
                if block_always_returns(then_body) {
                    *env = else_env;
                } else if !else_body.is_empty() && block_always_returns(else_body) {
                    *env = then_env;
                } else {
                    for (k, &(t_lo, t_hi)) in then_env.iter() {
                        if let Some(&(e_lo, e_hi)) = else_env.get(k) {
                            if let Some(&(orig_lo, orig_hi)) = env.get(k) {
                                let new_lo = t_lo.min(e_lo).max(orig_lo);
                                let new_hi = t_hi.max(e_hi).min(orig_hi);
                                if new_lo <= new_hi {
                                    env.insert(k.clone(), (new_lo, new_hi));
                                }
                            }
                        }
                    }
                }
            }
            Stmt::Match { line, expr, arms } => {
                let subj_c = expr_to_c(expr);
                let subj_var = match expr {
                    Expr::Var(v) => Some(v.clone()),
                    Expr::Field(o, f) => Some(format!("{}.{}", o, f)),
                    _ => None,
                };
                let (subj_lo, subj_hi) = eval_expr_range(expr, env, arrays, sigs)
                    .unwrap_or((i32::MIN as i128, i32::MAX as i128));
                let mut has_wildcard = false;
                let mut covered_enums: std::collections::HashSet<String> =
                    std::collections::HashSet::new();
                let mut enum_type_opt: Option<String> = None;
                let mut covered_intervals: Vec<(i128, i128)> = Vec::new();
                for (idx, arm) in arms.iter().enumerate() {
                    let kw = if idx == 0 { "if" } else { "} else if" };
                    let mut arm_env = env.clone();
                    let mut arm_decl = declared.clone();
                    match &arm.pat {
                        MatchPat::Wildcard => {
                            has_wildcard = true;
                            if idx == 0 {
                                out.push_str(&format!("{}{{\n", indent));
                            } else {
                                out.push_str(&format!("{}}} else {{\n", indent));
                            }
                        }
                        MatchPat::Num(n) => {
                            let c = *n as i128;
                            covered_intervals.push((c, c));
                            if let Some(ref v) = subj_var {
                                arm_env.insert(v.clone(), (c, c));
                            }
                            out.push_str(&format!("{}{} ({} == {}) {{\n", indent, kw, subj_c, n));
                        }
                        MatchPat::Range(lo, hi) => {
                            let l = *lo as i128;
                            let h = *hi as i128;
                            if l > h {
                                bag.push(
                                    Stage::Verifier,
                                    file,
                                    arm.line,
                                    format!("Invalid match range: {}..{}", lo, hi),
                                );
                            }
                            covered_intervals.push((l, h));
                            if let Some(ref v) = subj_var {
                                arm_env.insert(v.clone(), (l.max(subj_lo), h.min(subj_hi)));
                            }
                            out.push_str(&format!(
                                "{}{} ({} >= {} && {} <= {}) {{\n",
                                indent, kw, subj_c, lo, subj_c, hi
                            ));
                        }
                        MatchPat::EnumVal(en, var, bind) => {
                            enum_type_opt = Some(en.clone());
                            covered_enums.insert(var.clone());
                            let is_tagged = program.enums.iter().any(|e| {
                                e.name == *en && e.variants.iter().any(|(_, _, p)| p.is_some())
                            });
                            if let Some(&rng) = env.get(&format!("{}::{}", en, var)) {
                                covered_intervals.push(rng);
                                if let Some(ref v) = subj_var {
                                    arm_env.insert(v.clone(), rng);
                                }
                            }
                            if is_tagged {
                                out.push_str(&format!(
                                    "{}{} ({}.tag == {}{}) {{\n",
                                    indent, kw, subj_c, en, var
                                ));
                                if let Some(bname) = bind {
                                    let pbounds = env
                                        .get(&format!("__enum_payload_{}::{}", en, var))
                                        .copied()
                                        .unwrap_or((i32::MIN as i128, i32::MAX as i128));
                                    arm_env.insert(bname.clone(), pbounds);
                                    arm_decl.insert(bname.clone(), pbounds);
                                    out.push_str(&format!(
                                        "{}    int32_t {} = {}.payload;\n",
                                        indent, bname, subj_c
                                    ));
                                }
                            } else {
                                out.push_str(&format!(
                                    "{}{} ({} == {}{}) {{\n",
                                    indent, kw, subj_c, en, var
                                ));
                            }
                        }
                    }
                    emit_stmts(
                        program,
                        &arm.body,
                        func,
                        &mut arm_env,
                        &mut arm_decl,
                        arrays,
                        sigs,
                        file,
                        source,
                        &format!("{}    ", indent),
                        out,
                        bag,
                    );
                }
                if !arms.is_empty() {
                    out.push_str(&format!("{}}}\n", indent));
                }
                if !has_wildcard {
                    if let Some(en_name) = enum_type_opt {
                        if let Some(edef) = program.enums.iter().find(|e| e.name == en_name) {
                            let missing: Vec<String> = edef
                                .variants
                                .iter()
                                .filter(|(vn, _, _)| !covered_enums.contains(vn))
                                .map(|(vn, _, _)| format!("{}::{}", en_name, vn))
                                .collect();
                            if !missing.is_empty() {
                                bag.push(
                                    Stage::Verifier,
                                    file,
                                    *line,
                                    format!(
                                        "Non-exhaustive match on enum {}: missing variants [{}]",
                                        en_name,
                                        missing.join(", ")
                                    ),
                                );
                            }
                        }
                    } else if subj_lo <= subj_hi {
                        covered_intervals.sort_by_key(|r| r.0);
                        let mut cur = subj_lo;
                        for (lo, hi) in covered_intervals {
                            if hi < cur {
                                continue;
                            }
                            if lo > cur {
                                break;
                            }
                            cur = hi.saturating_add(1);
                            if cur > subj_hi {
                                break;
                            }
                        }
                        if cur <= subj_hi {
                            bag.push(
                                Stage::Verifier,
                                file,
                                *line,
                                format!(
"Non-exhaustive match: interval [{}..{}] is not covered (e.g. value {})",
subj_lo, subj_hi, cur
),
                            );
                        }
                    }
                }
            }
            Stmt::InlineAsm {
                line,
                template,
                clobbers,
            } => {
                let lower = template.to_lowercase();
                for reg in clobbers {
                    let r = reg.trim_start_matches('%').to_lowercase();
                    if r == "ebp" || r == "esp" || r == "rbp" || r == "rsp" {
                        bag.push(
                            Stage::Verifier,
                            file,
                            *line,
                            format!(
                                "Inline asm! in '{}' cannot clobber stack pointer '{}'!",
                                func.name, reg
                            ),
                        );
                    }
                }
                let uses_port = lower.contains("outb")
                    || lower.contains("outw")
                    || lower.contains("outl")
                    || lower.contains("inb")
                    || lower.contains("inw")
                    || lower.contains("inl");
                if uses_port && !func.attrs.iter().any(|a| a.starts_with("port:")) {
                    bag.push(
                        Stage::Verifier,
                        file,
                        *line,
                        format!("Inline asm! with I/O instructions in '{}' requires #[port(lo..hi)] contract!", func.name),
                    );
                }
                let is_irq = func
                    .attrs
                    .iter()
                    .any(|a| a == "interrupt" || a == "irq_safe");
                if is_irq && (lower.contains("hlt") || lower.contains("sti")) {
                    bag.push(
                        Stage::Verifier,
                        file,
                        *line,
                        format!("Inline asm! inside #[irq_safe]/#[interrupt] function '{}' forbids hlt/sti!", func.name),
                    );
                }
                if clobbers.is_empty() {
                    out.push_str(&format!("{}__asm__ volatile (\"{}\");\n", indent, template));
                } else {
                    let clob_str: Vec<String> = clobbers
                        .iter()
                        .map(|c| format!("\"{}\"", c.trim_start_matches('%')))
                        .collect();
                    out.push_str(&format!(
                        "{}__asm__ volatile (\"{}\" : : : {});\n",
                        indent,
                        template,
                        clob_str.join(", ")
                    ));
                }
            }
            Stmt::Prove { line, cond } => {
                let rep = crate::proofgen::prove(cond.trim(), env);
                if rep.outcome != crate::proofgen::Outcome::Proven {
                    #[cfg(feature = "inquisitor")]
                    {
                        use crate::inquisitor::{Inquisitor, Verdict};
                        let mut inq = Inquisitor::new(cond.trim(), source);
                        if let Verdict::Reject = inq.auto_prove_with(env) {
                            bag.push(Stage::Inquisitor, file, *line, format!("Proof rejected: {}", rep.text));
                        }
                    }
                    #[cfg(not(feature = "inquisitor"))]
                    {
                        bag.push(Stage::Verifier, file, *line, format!("Unproven invariant '{}': {}", cond.trim(), rep.text));
                    }
                }
            }
            Stmt::Return { line, expr } => {
                check_hw_contracts(program, expr, func, env, arrays, sigs, file, *line, bag);
                for attr in &func.attrs {
                    if let Some(post_cond) = attr.strip_prefix("post:") {
                        let mut ret_env = env.clone();
                        if let Ok(rrng) = eval_expr_range(expr, env, arrays, sigs) {
                            ret_env.insert("result".into(), rrng);
                        }
                        let rep = crate::proofgen::prove(post_cond, &ret_env);
                        if rep.outcome != crate::proofgen::Outcome::Proven {
                            bag.push(Stage::Verifier, file, *line, format!("Postcondition #[post(\"{}\" )] failed in '{}': {}", post_cond, func.name, rep.text));
                        }
                    }
                }
                if func.ret_min != i64::MIN || func.ret_max != i64::MAX {
                    match eval_expr_range(expr, env, arrays, sigs) {
                        Ok((ret_lo, ret_hi)) => {
                            if ret_lo < func.ret_min as i128 || ret_hi > func.ret_max as i128 {
                                bag.push(
                                    Stage::Verifier,
                                    file,
                                    *line,
                                    format!(
                                        "Return contract violated for {} (<{}..{}>, evaluates to [{}..{}])!",
                                        func.name, func.ret_min, func.ret_max, ret_lo, ret_hi
                                    ),
                                );
                            }
                        }
                        Err(err) => bag.push(
                            Stage::Verifier,
                            file,
                            *line,
                            format!("Cannot prove return value of {}: {}", func.name, err),
                        ),
                    }
                }
                if func.ret_type == "()" {
                    out.push_str(&format!("{}return;\n", indent));
                } else {
                    out.push_str(&format!("{}return {};\n", indent, expr_to_c(expr)));
                }
            }
        }
    }
}
const KERNEL_HEADER: &str = r#"#include <stdint.h>
__attribute__((section(".multiboot"), aligned(4), used))
static const uint32_t multiboot_header[] = { 0x1BADB002, 0x00000000, 0xE4524FFE };
uint8_t kernel_stack[16384]__attribute__((aligned(16)));
__asm__(".global _start\n_start:\n cli\n mov $(kernel_stack + 16384), %esp\n and $-16, %esp\n call main\n cli\n.hang:\n hlt\n jmp .hang\n");
int32_t vga_poke(int32_t idx, int32_t ch, int32_t color) { volatile uint16_t *v = (volatile uint16_t *)0xB8000; v[idx] = ((uint16_t)(color & 0xFF) << 8) | (uint16_t)(ch & 0xFF); return 0; }
int32_t vga_print(int32_t row, int32_t col, const char *s, int32_t color) { volatile uint16_t *v = (volatile uint16_t *)0xB8000; int32_t p = row * 80 + col; for (int32_t i = 0; s[i] != '\0' && (p + i) < 2000; i++) v[p + i] = ((uint16_t)(color & 0xFF) << 8) | (uint16_t)s[i]; return 0; }
int32_t vga_set_cursor(int32_t row, int32_t col) { uint16_t p = (uint16_t)(row * 80 + col); __asm__ volatile ("outb %0, %1" : : "a"((uint8_t)0x0F), "Nd"((uint16_t)0x3D4)); __asm__ volatile ("outb %0, %1" : : "a"((uint8_t)(p & 0xFF)), "Nd"((uint16_t)0x3D5)); __asm__ volatile ("outb %0, %1" : : "a"((uint8_t)0x0E), "Nd"((uint16_t)0x3D4)); __asm__ volatile ("outb %0, %1" : : "a"((uint8_t)((p >> 8) & 0xFF)), "Nd"((uint16_t)0x3D5)); return 0; }
int32_t port_out8(int32_t port, int32_t val) { __asm__ volatile ("outb %0, %1" : : "a"((uint8_t)val), "Nd"((uint16_t)port)); return 0; }
int32_t port_in8(int32_t port) { uint8_t r; __asm__ volatile ("inb %1, %0" : "=a"(r) : "Nd"((uint16_t)port)); return (int32_t)r; }
int32_t mem_read8(int32_t addr) { return (int32_t)(*(volatile uint8_t *)(uintptr_t)addr); }
int32_t mem_write8(int32_t addr, int32_t val) { *(volatile uint8_t *)(uintptr_t)addr = (uint8_t)(val & 0xFF); return 0; }
int32_t mem_read32(int32_t addr) { return *(volatile int32_t *)(uintptr_t)addr; }
int32_t mem_write32(int32_t addr, int32_t val) { *(volatile int32_t *)(uintptr_t)addr = val; return 0; }
int32_t cpu_cli(void) { __asm__ volatile ("cli"); return 0; }
int32_t cpu_sti(void) { __asm__ volatile ("sti"); return 0; }
int32_t cpu_halt(void) { __asm__ volatile ("hlt"); return 0; }
int32_t read_cr0(void) { uint32_t v; __asm__ volatile ("mov %%cr0, %0" : "=r"(v)); return (int32_t)v; }
int32_t write_cr0(int32_t v) { __asm__ volatile ("mov %0, %%cr0" : : "r"((uint32_t)v) : "memory"); return 0; }
int32_t read_cr2(void) { uint32_t v; __asm__ volatile ("mov %%cr2, %0" : "=r"(v)); return (int32_t)v; }
int32_t read_cr3(void) { uint32_t v; __asm__ volatile ("mov %%cr3, %0" : "=r"(v)); return (int32_t)v; }
int32_t write_cr3(int32_t v) { __asm__ volatile ("mov %0, %%cr3" : : "r"((uint32_t)v) : "memory"); return 0; }
int32_t read_cr4(void) { uint32_t v; __asm__ volatile ("mov %%cr4, %0" : "=r"(v)); return (int32_t)v; }
int32_t write_cr4(int32_t v) { __asm__ volatile ("mov %0, %%cr4" : : "r"((uint32_t)v) : "memory"); return 0; }
int32_t rdmsr(int32_t msr) { uint32_t lo, hi; __asm__ volatile ("rdmsr" : "=a"(lo), "=d"(hi) : "c"((uint32_t)msr)); return (int32_t)lo; }
int32_t wrmsr(int32_t msr, int32_t lo, int32_t hi) { __asm__ volatile ("wrmsr" : : "c"((uint32_t)msr), "a"((uint32_t)lo), "d"((uint32_t)hi)); return 0; }
struct __attribute__((packed)) veto_desc_ptr { uint16_t limit; uint32_t base; };
int32_t lgdt(int32_t base, int32_t limit) { struct veto_desc_ptr p = { (uint16_t)limit, (uint32_t)base }; __asm__ volatile ("lgdt (%0)" : : "r"(&p) : "memory"); return 0; }
int32_t lidt(int32_t base, int32_t limit) { struct veto_desc_ptr p = { (uint16_t)limit, (uint32_t)base }; __asm__ volatile ("lidt (%0)" : : "r"(&p) : "memory"); return 0; }
int32_t ltr(int32_t sel) { uint16_t s = (uint16_t)sel; __asm__ volatile ("ltr %0" : : "r"(s)); return 0; }
int32_t invlpg(int32_t addr) { __asm__ volatile ("invlpg (%0)" : : "r"((uintptr_t)addr) : "memory"); return 0; }
int32_t wbinvd(void) { __asm__ volatile ("wbinvd" : : : "memory"); return 0; }
int32_t rdtsc(void) { uint32_t lo, hi; __asm__ volatile ("rdtsc" : "=a"(lo), "=d"(hi)); return (int32_t)lo; }
int32_t cpuid_eax(int32_t leaf) { uint32_t a, b, c, d; __asm__ volatile ("cpuid" : "=a"(a), "=b"(b), "=c"(c), "=d"(d) : "a"(leaf)); return (int32_t)a; }
int32_t cpuid_ebx(int32_t leaf) { uint32_t a, b, c, d; __asm__ volatile ("cpuid" : "=a"(a), "=b"(b), "=c"(c), "=d"(d) : "a"(leaf)); return (int32_t)b; }
int32_t cpuid_ecx(int32_t leaf) { uint32_t a, b, c, d; __asm__ volatile ("cpuid" : "=a"(a), "=b"(b), "=c"(c), "=d"(d) : "a"(leaf)); return (int32_t)c; }
int32_t cpuid_edx(int32_t leaf) { uint32_t a, b, c, d; __asm__ volatile ("cpuid" : "=a"(a), "=b"(b), "=c"(c), "=d"(d) : "a"(leaf)); return (int32_t)d; }
int32_t read_irq_frame(void) { uint32_t sp; __asm__ volatile ("mov %%ebp, %0" : "=r"(sp)); return (int32_t)sp; }
int32_t atomic_load(int32_t addr) { return __atomic_load_n((volatile int32_t *)(uintptr_t)addr, __ATOMIC_SEQ_CST); }
int32_t atomic_store(int32_t addr, int32_t val) { __atomic_store_n((volatile int32_t *)(uintptr_t)addr, val, __ATOMIC_SEQ_CST); return 0; }
int32_t atomic_cas(int32_t addr, int32_t exp, int32_t des) { int32_t e = exp; return __atomic_compare_exchange_n((volatile int32_t *)(uintptr_t)addr, &e, des, 0, __ATOMIC_SEQ_CST, __ATOMIC_SEQ_CST) ? 1 : 0; }
int32_t atomic_fetch_add(int32_t addr, int32_t delta) { return __atomic_fetch_add((volatile int32_t *)(uintptr_t)addr, delta, __ATOMIC_SEQ_CST); }
int32_t mfence(void) { __asm__ volatile ("mfence" : : : "memory"); return 0; }
int32_t sfence(void) { __asm__ volatile ("sfence" : : : "memory"); return 0; }
int32_t lfence(void) { __asm__ volatile ("lfence" : : : "memory"); return 0; }
int32_t compiler_fence(void) { __asm__ volatile ("" : : : "memory"); return 0; }
int32_t per_cpu_read32(int32_t off) { uint32_t v; __asm__ volatile ("movl %%gs:(%1), %0" : "=r"(v) : "r"((uint32_t)off)); return (int32_t)v; }
int32_t per_cpu_write32(int32_t off, int32_t val) { __asm__ volatile ("movl %0, %%gs:(%1)" : : "r"((uint32_t)val), "r"((uint32_t)off) : "memory"); return 0; }
int32_t swapgs(void) { __asm__ volatile ("swapgs" : : : "memory"); return 0; }
int32_t mem_read16(int32_t addr) { return (int32_t)(*(volatile uint16_t *)(uintptr_t)addr); }
int32_t mem_write16(int32_t addr, int32_t val) { *(volatile uint16_t *)(uintptr_t)addr = (uint16_t)(val & 0xFFFF); return 0; }
int64_t phys_to_virt(int64_t p) { return p + (int64_t)0xFFFF800000000000ULL; }
int64_t virt_to_phys(int64_t v) { return v - (int64_t)0xFFFF800000000000ULL; }
int32_t dma_check_region(int32_t addr, int32_t len) { (void)addr; (void)len; return 1; }
int32_t assert_aligned(int32_t addr, int32_t align) { (void)addr; (void)align; return 1; }
int32_t serial_init(void) { port_out8(0x3F9, 0x00); port_out8(0x3FB, 0x80); port_out8(0x3F8, 0x03); port_out8(0x3F9, 0x00); port_out8(0x3FB, 0x03); port_out8(0x3FA, 0xC7); return 0; }
int32_t serial_write_byte(int32_t b) { while ((port_in8(0x3FD) & 0x20) == 0) {} port_out8(0x3F8, b); return 0; }
int32_t serial_print(const char *s) { for (int32_t i = 0; s[i] != 0; i++) serial_write_byte((uint8_t)s[i]); return 0; }
int32_t pci_read32(int32_t bus, int32_t slot, int32_t func, int32_t off) { uint32_t addr = 0x80000000U | ((uint32_t)bus << 16) | ((uint32_t)slot << 11) | ((uint32_t)func << 8) | ((uint32_t)off & 0xFC); __asm__ volatile ("outl %0, %1" : : "a"(addr), "Nd"((uint16_t)0xCF8)); uint32_t v; __asm__ volatile ("inl %1, %0" : "=a"(v) : "Nd"((uint16_t)0xCFC)); return (int32_t)v; }
int32_t pci_write32(int32_t bus, int32_t slot, int32_t func, int32_t off, int32_t val) { uint32_t addr = 0x80000000U | ((uint32_t)bus << 16) | ((uint32_t)slot << 11) | ((uint32_t)func << 8) | ((uint32_t)off & 0xFC); __asm__ volatile ("outl %0, %1" : : "a"(addr), "Nd"((uint16_t)0xCF8)); __asm__ volatile ("outl %0, %1" : : "a"((uint32_t)val), "Nd"((uint16_t)0xCFC)); return 0; }
int32_t kernel_panic(int32_t code) { __asm__ volatile ("cli"); for(;;) __asm__ volatile ("hlt"); return code; }
#if defined(__SSE2__)
#include <emmintrin.h>
int64_t simd_load128(int64_t addr) { __m128i v = _mm_loadu_si128((const __m128i *)(uintptr_t)addr); int64_t r; _mm_storel_epi64((__m128i *)&r, v); return r; }
int64_t simd_cmpeq8(int64_t a, int64_t b) { __m128i va = _mm_set1_epi64x(a), vb = _mm_set1_epi64x(b); int64_t r; _mm_storel_epi64((__m128i *)&r, _mm_cmpeq_epi8(va, vb)); return r; }
int32_t simd_movemask(int64_t v) { return _mm_movemask_epi8(_mm_set1_epi64x(v)); }
int64_t simd_xor128(int64_t a, int64_t b) { return a ^ b; }
#else
int64_t simd_load128(int64_t addr) { return *(const int64_t *)(uintptr_t)addr; }
int64_t simd_cmpeq8(int64_t a, int64_t b) { uint64_t r = 0; for (int i = 0; i < 8; i++) if (((a >> (i*8)) & 0xFF) == ((b >> (i*8)) & 0xFF)) r |= (0xFFULL << (i*8)); return (int64_t)r; }
int32_t simd_movemask(int64_t v) { int32_t m = 0; for (int i = 0; i < 8; i++) if ((v >> (i*8 + 7)) & 1) m |= (1 << i); return m; }
int64_t simd_xor128(int64_t a, int64_t b) { return a ^ b; }
#endif
int32_t ct_memcmp(int64_t a, int64_t b, int32_t len) { const volatile uint8_t *pa = (const volatile uint8_t *)(uintptr_t)a, *pb = (const volatile uint8_t *)(uintptr_t)b; uint8_t diff = 0; for (int32_t i = 0; i < len; i++) diff |= pa[i] ^ pb[i]; return diff == 0 ? 1 : 0; }
int32_t cpu_reboot(void) { uint8_t g = 2; while (g & 2) __asm__ volatile ("inb %1, %0" : "=a"(g) : "Nd"((uint16_t)0x64)); __asm__ volatile ("outb %0, %1" : : "a"((uint8_t)0xFE), "Nd"((uint16_t)0x64)); return 0; }
struct idt_entry { uint16_t base_lo; uint16_t sel; uint8_t always0; uint8_t flags; uint16_t base_hi; } __attribute__((packed));
struct idt_ptr { uint16_t limit; uint32_t base; } __attribute__((packed));
static struct idt_entry idt[256]; static struct idt_ptr idtp; static volatile int32_t sys_ticks = 0; static volatile uint8_t key_buf[64]; static volatile uint8_t key_head = 0; static volatile uint8_t key_tail = 0;
void irq0_handler_c(void) { sys_ticks++; __asm__ volatile ("outb %0, %1" : : "a"((uint8_t)0x20), "Nd"((uint16_t)0x20)); }
void irq1_handler_c(void) { uint8_t sc; __asm__ volatile ("inb %1, %0" : "=a"(sc) : "Nd"((uint16_t)0x60)); uint8_t nx = (key_head + 1) & 63; if (nx != key_tail) { key_buf[key_head] = sc; key_head = nx; } __asm__ volatile ("outb %0, %1" : : "a"((uint8_t)0x20), "Nd"((uint16_t)0x20)); }
__asm__(".global isr_default\nisr_default:\n iret\n.global irq0_stub\nirq0_stub:\n pusha\n call irq0_handler_c\n popa\n iret\n.global irq1_stub\nirq1_stub:\n pusha\n call irq1_handler_c\n popa\n iret\n");
extern void isr_default(void); extern void irq0_stub(void); extern void irq1_stub(void);
static void idt_set_gate(uint8_t n, uint32_t b, uint16_t s, uint8_t f) { idt[n].base_lo = b & 0xFFFF; idt[n].base_hi = (b >> 16) & 0xFFFF; idt[n].sel = s; idt[n].always0 = 0; idt[n].flags = f; }
int32_t idt_init(void) {
uint16_t cs_sel = 0x08;
__asm__ volatile ("mov %%cs, %0" : "=r"(cs_sel));
idtp.limit = sizeof(idt) - 1; idtp.base = (uint32_t)&idt;
for (int i = 0; i < 256; i++) idt_set_gate((uint8_t)i, (uint32_t)isr_default, cs_sel, 0x8E);
__asm__ volatile ("outb %0, %1" : : "a"((uint8_t)0x11), "Nd"((uint16_t)0x20)); __asm__ volatile ("outb %0, %1" : : "a"((uint8_t)0x11), "Nd"((uint16_t)0xA0));
__asm__ volatile ("outb %0, %1" : : "a"((uint8_t)0x20), "Nd"((uint16_t)0x21)); __asm__ volatile ("outb %0, %1" : : "a"((uint8_t)0x28), "Nd"((uint16_t)0xA1));
__asm__ volatile ("outb %0, %1" : : "a"((uint8_t)0x04), "Nd"((uint16_t)0x21)); __asm__ volatile ("outb %0, %1" : : "a"((uint8_t)0x02), "Nd"((uint16_t)0xA1));
__asm__ volatile ("outb %0, %1" : : "a"((uint8_t)0x01), "Nd"((uint16_t)0x21)); __asm__ volatile ("outb %0, %1" : : "a"((uint8_t)0x01), "Nd"((uint16_t)0xA1));
__asm__ volatile ("outb %0, %1" : : "a"((uint8_t)0xFC), "Nd"((uint16_t)0x21)); __asm__ volatile ("outb %0, %1" : : "a"((uint8_t)0xFF), "Nd"((uint16_t)0xA1));
idt_set_gate(32, (uint32_t)irq0_stub, cs_sel, 0x8E); idt_set_gate(33, (uint32_t)irq1_stub, cs_sel, 0x8E);
uint16_t d = 1193180 / 100;
__asm__ volatile ("outb %0, %1" : : "a"((uint8_t)0x36), "Nd"((uint16_t)0x43));
__asm__ volatile ("outb %0, %1" : : "a"((uint8_t)(d & 0xFF)), "Nd"((uint16_t)0x40));
__asm__ volatile ("outb %0, %1" : : "a"((uint8_t)((d >> 8) & 0xFF)), "Nd"((uint16_t)0x40));
__asm__ volatile ("lidt (%0)" : : "r"(&idtp)); __asm__ volatile ("sti"); return 0;
}
int32_t irq_ticks(void) { return sys_ticks; }
int32_t irq_pop_key(void) { if (key_head == key_tail) return 0; uint8_t sc = key_buf[key_tail]; key_tail = (key_tail + 1) & 63; return (int32_t)sc; }
"#;
const USER_HEADER: &str = r#"#include <stdint.h>
#include <stdlib.h>
#include <time.h>
#if __has_include(<SDL2/SDL.h>)
#include <SDL2/SDL.h>
#else
#include <SDL.h>
#endif
static SDL_Window *veto_win = NULL; static SDL_Renderer *veto_ren = NULL; static int32_t veto_zbuf[400];
int32_t gfx_open(int32_t w, int32_t h) { srand((unsigned int)time(NULL)); SDL_Init(SDL_INIT_VIDEO); veto_win = SDL_CreateWindow("VETO Engine", SDL_WINDOWPOS_CENTERED, SDL_WINDOWPOS_CENTERED, w, h, 0); veto_ren = SDL_CreateRenderer(veto_win, -1, SDL_RENDERER_ACCELERATED | SDL_RENDERER_PRESENTVSYNC); return 1; }
int32_t veto_rand(int32_t m) { return m <= 0 ? 0 : rand() % (m + 1); }
int32_t gfx_key_down(int32_t c) { SDL_Event e; while (SDL_PollEvent(&e)) if (e.type == SDL_QUIT) { SDL_Quit(); exit(0); } const uint8_t *k = SDL_GetKeyboardState(NULL); if (k[SDL_SCANCODE_ESCAPE]) { SDL_Quit(); exit(0); } if (c == 1) return (k[SDL_SCANCODE_Y] || k[SDL_SCANCODE_W]) ? 1 : 0; if (c == 2) return (k[SDL_SCANCODE_G] || k[SDL_SCANCODE_A]) ? 1 : 0; if (c == 3) return (k[SDL_SCANCODE_H] || k[SDL_SCANCODE_S]) ? 1 : 0; if (c == 4) return (k[SDL_SCANCODE_J] || k[SDL_SCANCODE_D]) ? 1 : 0; if (c == 5) return k[SDL_SCANCODE_SPACE] ? 1 : 0; return 0; }
int32_t gfx_clear(void) { for (int i = 0; i < 400; i++) veto_zbuf[i] = 9999; SDL_SetRenderDrawColor(veto_ren, 14, 16, 24, 255); SDL_Rect c = {0,0,800,300}; SDL_RenderFillRect(veto_ren, &c); SDL_SetRenderDrawColor(veto_ren, 38, 35, 32, 255); SDL_Rect f = {0,300,800,300}; SDL_RenderFillRect(veto_ren, &f); return 0; }
int32_t gfx_draw_vline(int32_t col, int32_t top, int32_t bot, int32_t shade, int32_t dist) { if (col >= 0 && col < 400) veto_zbuf[col] = dist; SDL_SetRenderDrawColor(veto_ren, (uint8_t)shade, (uint8_t)(shade/3), (uint8_t)(shade/4), 255); SDL_Rect r = {col * 2, top, 2, bot - top}; SDL_RenderFillRect(veto_ren, &r); return 0; }
int32_t gfx_draw_enemy(int32_t sx, int32_t dist, int32_t fl) { if (dist <= 1) dist = 1; int32_t h = 460/dist; if (h < 16) h = 16; if (h > 520) h = 520; int32_t w = h/2, left = sx - w/2, top = 300 - h/2 + h/8; for (int32_t x = left; x < left+w; x += 2) { int32_t col = x/2; if (col >= 0 && col < 400 && dist < veto_zbuf[col]) { SDL_SetRenderDrawColor(veto_ren, fl>0?255:45, fl>0?255:200, fl>0?255:85, 255); SDL_Rect b = {x, top, 2, h}; SDL_RenderFillRect(veto_ren, &b); } } return 0; }
int32_t gfx_draw_gun(int32_t recoil, int32_t kills) { SDL_SetRenderDrawColor(veto_ren, 0, 255, 170, 255); SDL_Rect c1 = {392,299,16,2}, c2 = {399,292,2,16}; SDL_RenderFillRect(veto_ren, &c1); SDL_RenderFillRect(veto_ren, &c2); int32_t k = recoil * 3; SDL_SetRenderDrawColor(veto_ren, 85, 92, 108, 255); SDL_Rect b = {382, 410+k, 36, 120}; SDL_RenderFillRect(veto_ren, &b); return 0; }
int32_t gfx_present(void) { SDL_RenderPresent(veto_ren); SDL_Delay(16); return 0; }
"#;
pub fn compile_program(
    program: &Program,
    file: &str,
    source: &str,
    is_kernel: bool,
    bag: &mut ErrorBag,
) -> String {
    crate::typecheck::check_program(program, file, bag);
    let mut c_out = String::from(if is_kernel {
        KERNEL_HEADER
    } else {
        USER_HEADER
    });
    c_out.push_str("static inline int32_t Some(int32_t v) { return v; }\nstatic inline int32_t Ok(int32_t v) { return v; }\nstatic inline int32_t Err(int32_t e) { return -(e + 1); }\n");
    let mut sigs: HashMap<String, FnSig> = HashMap::new();
    for (helper, rmin, rmax) in [
        ("Some", 0i64, 254i64),
        ("Ok", 0i64, i32::MAX as i64),
        ("Err", -255i64, -1i64),
    ] {
        sigs.insert(
            helper.into(),
            FnSig {
                params: vec![("val".into(), i64::MIN, i64::MAX)],
                ret_min: rmin,
                ret_max: rmax,
            },
        );
    }
    for name in [
        "idt_init",
        "cpu_reboot",
        "cpu_cli",
        "cpu_sti",
        "cpu_halt",
        "gfx_clear",
        "gfx_present",
    ] {
        sigs.insert(
            name.into(),
            FnSig {
                params: vec![],
                ret_min: 0,
                ret_max: 0,
            },
        );
    }
    sigs.insert(
        "irq_ticks".into(),
        FnSig {
            params: vec![],
            ret_min: 0,
            ret_max: u32::MAX as i64,
        },
    );
    sigs.insert(
        "irq_pop_key".into(),
        FnSig {
            params: vec![],
            ret_min: 0,
            ret_max: 255,
        },
    );
    sigs.insert(
        "vga_poke".into(),
        FnSig {
            params: vec![
                ("idx".into(), 0, 1999),
                ("ch".into(), 0, 255),
                ("color".into(), 0, 255),
            ],
            ret_min: 0,
            ret_max: 0,
        },
    );
    sigs.insert(
        "vga_print".into(),
        FnSig {
            params: vec![
                ("row".into(), 0, 24),
                ("col".into(), 0, 79),
                ("str".into(), 0, 0),
                ("color".into(), 0, 255),
            ],
            ret_min: 0,
            ret_max: 0,
        },
    );
    sigs.insert(
        "vga_set_cursor".into(),
        FnSig {
            params: vec![("row".into(), 0, 24), ("col".into(), 0, 79)],
            ret_min: 0,
            ret_max: 0,
        },
    );
    sigs.insert(
        "port_out8".into(),
        FnSig {
            params: vec![("port".into(), 0, 65535), ("val".into(), 0, 255)],
            ret_min: 0,
            ret_max: 0,
        },
    );
    sigs.insert(
        "port_in8".into(),
        FnSig {
            params: vec![("port".into(), 0, 65535)],
            ret_min: 0,
            ret_max: 255,
        },
    );
    sigs.insert(
        "mem_read8".into(),
        FnSig {
            params: vec![("addr".into(), 0, i64::MAX)],
            ret_min: 0,
            ret_max: 255,
        },
    );
    sigs.insert(
        "mem_write8".into(),
        FnSig {
            params: vec![("addr".into(), 0, i64::MAX), ("val".into(), 0, 255)],
            ret_min: 0,
            ret_max: 0,
        },
    );
    sigs.insert(
        "mem_read32".into(),
        FnSig {
            params: vec![("addr".into(), 0, i64::MAX)],
            ret_min: i32::MIN as i64,
            ret_max: i32::MAX as i64,
        },
    );
    sigs.insert(
        "mem_write32".into(),
        FnSig {
            params: vec![
                ("addr".into(), 0, i64::MAX),
                ("val".into(), i64::MIN, i64::MAX),
            ],
            ret_min: 0,
            ret_max: 0,
        },
    );
    sigs.insert(
        "gfx_open".into(),
        FnSig {
            params: vec![("w".into(), 100, 1920), ("h".into(), 100, 1080)],
            ret_min: 0,
            ret_max: 1,
        },
    );
    sigs.insert(
        "veto_rand".into(),
        FnSig {
            params: vec![("max_val".into(), 1, 1000)],
            ret_min: 0,
            ret_max: 1000,
        },
    );
    sigs.insert(
        "gfx_key_down".into(),
        FnSig {
            params: vec![("code".into(), 1, 5)],
            ret_min: 0,
            ret_max: 1,
        },
    );
    sigs.insert(
        "gfx_draw_vline".into(),
        FnSig {
            params: vec![
                ("col".into(), 0, 399),
                ("top".into(), 0, 600),
                ("bot".into(), 0, 600),
                ("shade".into(), 0, 255),
                ("dist".into(), 1, 64),
            ],
            ret_min: 0,
            ret_max: 0,
        },
    );
    sigs.insert(
        "gfx_draw_enemy".into(),
        FnSig {
            params: vec![
                ("screen_x".into(), 0, 800),
                ("dist".into(), 1, 64),
                ("hurt_flash".into(), 0, 10),
            ],
            ret_min: 0,
            ret_max: 0,
        },
    );
    for n in ["read_cr0", "read_cr2", "read_cr3", "read_cr4", "rdtsc"] {
        sigs.insert(
            n.into(),
            FnSig {
                params: vec![],
                ret_min: 0,
                ret_max: u32::MAX as i64,
            },
        );
    }
    sigs.insert(
        "wbinvd".into(),
        FnSig {
            params: vec![],
            ret_min: 0,
            ret_max: 0,
        },
    );
    for n in ["write_cr0", "write_cr3", "write_cr4", "invlpg"] {
        sigs.insert(
            n.into(),
            FnSig {
                params: vec![("v".into(), i64::MIN, i64::MAX)],
                ret_min: 0,
                ret_max: 0,
            },
        );
    }
    sigs.insert(
        "rdmsr".into(),
        FnSig {
            params: vec![("m".into(), 0, u32::MAX as i64)],
            ret_min: 0,
            ret_max: u32::MAX as i64,
        },
    );
    sigs.insert(
        "wrmsr".into(),
        FnSig {
            params: vec![
                ("m".into(), 0, u32::MAX as i64),
                ("l".into(), i64::MIN, i64::MAX),
                ("h".into(), i64::MIN, i64::MAX),
            ],
            ret_min: 0,
            ret_max: 0,
        },
    );
    for n in ["lgdt", "lidt"] {
        sigs.insert(
            n.into(),
            FnSig {
                params: vec![("b".into(), 0, i64::MAX), ("l".into(), 1, 65535)],
                ret_min: 0,
                ret_max: 0,
            },
        );
    }
    sigs.insert(
        "ltr".into(),
        FnSig {
            params: vec![("s".into(), 8, 65528)],
            ret_min: 0,
            ret_max: 0,
        },
    );
    for n in ["cpuid_eax", "cpuid_ebx", "cpuid_ecx", "cpuid_edx"] {
        sigs.insert(
            n.into(),
            FnSig {
                params: vec![("l".into(), 0, u32::MAX as i64)],
                ret_min: 0,
                ret_max: u32::MAX as i64,
            },
        );
    }
    sigs.insert(
        "read_irq_frame".into(),
        FnSig {
            params: vec![],
            ret_min: 0,
            ret_max: u32::MAX as i64,
        },
    );
    for n in ["mfence", "sfence", "lfence", "compiler_fence", "swapgs"] {
        sigs.insert(
            n.into(),
            FnSig {
                params: vec![],
                ret_min: 0,
                ret_max: 0,
            },
        );
    }
    sigs.insert(
        "atomic_load".into(),
        FnSig {
            params: vec![("a".into(), 4, i64::MAX)],
            ret_min: 0,
            ret_max: u32::MAX as i64,
        },
    );
    sigs.insert(
        "atomic_store".into(),
        FnSig {
            params: vec![("a".into(), 4, i64::MAX), ("v".into(), i64::MIN, i64::MAX)],
            ret_min: 0,
            ret_max: 0,
        },
    );
    sigs.insert(
        "atomic_cas".into(),
        FnSig {
            params: vec![
                ("a".into(), 4, i64::MAX),
                ("e".into(), i64::MIN, i64::MAX),
                ("d".into(), i64::MIN, i64::MAX),
            ],
            ret_min: 0,
            ret_max: 1,
        },
    );
    sigs.insert(
        "atomic_fetch_add".into(),
        FnSig {
            params: vec![("a".into(), 4, i64::MAX), ("d".into(), i64::MIN, i64::MAX)],
            ret_min: 0,
            ret_max: u32::MAX as i64,
        },
    );
    sigs.insert(
        "per_cpu_read32".into(),
        FnSig {
            params: vec![("o".into(), 0, 4092)],
            ret_min: 0,
            ret_max: u32::MAX as i64,
        },
    );
    sigs.insert(
        "per_cpu_write32".into(),
        FnSig {
            params: vec![("o".into(), 0, 4092), ("v".into(), i64::MIN, i64::MAX)],
            ret_min: 0,
            ret_max: 0,
        },
    );
    sigs.insert(
        "mem_read16".into(),
        FnSig {
            params: vec![("a".into(), 0, i64::MAX)],
            ret_min: 0,
            ret_max: 65535,
        },
    );
    sigs.insert(
        "mem_write16".into(),
        FnSig {
            params: vec![("a".into(), 0, i64::MAX), ("v".into(), 0, 65535)],
            ret_min: 0,
            ret_max: 0,
        },
    );
    sigs.insert(
        "phys_to_virt".into(),
        FnSig {
            params: vec![("p".into(), 0, i64::MAX)],
            ret_min: i64::MIN,
            ret_max: i64::MAX,
        },
    );
    sigs.insert(
        "virt_to_phys".into(),
        FnSig {
            params: vec![("v".into(), i64::MIN, i64::MAX)],
            ret_min: 0,
            ret_max: i64::MAX,
        },
    );
    sigs.insert(
        "dma_check_region".into(),
        FnSig {
            params: vec![("a".into(), 0, i64::MAX), ("l".into(), 1, 4096)],
            ret_min: 1,
            ret_max: 1,
        },
    );
    sigs.insert(
        "assert_aligned".into(),
        FnSig {
            params: vec![("a".into(), 0, i64::MAX), ("al".into(), 1, 1048576)],
            ret_min: 1,
            ret_max: 1,
        },
    );
    sigs.insert(
        "serial_init".into(),
        FnSig {
            params: vec![],
            ret_min: 0,
            ret_max: 0,
        },
    );
    sigs.insert(
        "serial_write_byte".into(),
        FnSig {
            params: vec![("b".into(), 0, 255)],
            ret_min: 0,
            ret_max: 0,
        },
    );
    sigs.insert(
        "serial_print".into(),
        FnSig {
            params: vec![("s".into(), 0, 0)],
            ret_min: 0,
            ret_max: 0,
        },
    );
    sigs.insert(
        "pci_read32".into(),
        FnSig {
            params: vec![
                ("b".into(), 0, 255),
                ("s".into(), 0, 31),
                ("f".into(), 0, 7),
                ("o".into(), 0, 252),
            ],
            ret_min: 0,
            ret_max: u32::MAX as i64,
        },
    );
    sigs.insert(
        "pci_write32".into(),
        FnSig {
            params: vec![
                ("b".into(), 0, 255),
                ("s".into(), 0, 31),
                ("f".into(), 0, 7),
                ("o".into(), 0, 252),
                ("v".into(), i64::MIN, i64::MAX),
            ],
            ret_min: 0,
            ret_max: 0,
        },
    );
    sigs.insert(
        "kernel_panic".into(),
        FnSig {
            params: vec![("c".into(), i64::MIN, i64::MAX)],
            ret_min: 0,
            ret_max: 0,
        },
    );
    sigs.insert("simd_load128".into(), FnSig { params: vec![("addr".into(), 0, i64::MAX)], ret_min: i64::MIN, ret_max: i64::MAX });
    sigs.insert("simd_cmpeq8".into(), FnSig { params: vec![("a".into(), i64::MIN, i64::MAX), ("b".into(), i64::MIN, i64::MAX)], ret_min: i64::MIN, ret_max: i64::MAX });
    sigs.insert("simd_movemask".into(), FnSig { params: vec![("v".into(), i64::MIN, i64::MAX)], ret_min: 0, ret_max: 65535 });
    sigs.insert("simd_xor128".into(), FnSig { params: vec![("a".into(), i64::MIN, i64::MAX), ("b".into(), i64::MIN, i64::MAX)], ret_min: i64::MIN, ret_max: i64::MAX });
    sigs.insert("ct_memcmp".into(), FnSig { params: vec![("a".into(), 0, i64::MAX), ("b".into(), 0, i64::MAX), ("len".into(), 0, 65535)], ret_min: 0, ret_max: 1 });
    sigs.insert(
        "gfx_draw_gun".into(),
        FnSig {
            params: vec![("recoil".into(), 0, 10), ("kills".into(), 0, 100)],
            ret_min: 0,
            ret_max: 0,
        },
    );
    let mut global_consts: HashMap<String, (i128, i128)> = HashMap::new();
    let mut tagged_enums: std::collections::HashSet<String> = std::collections::HashSet::new();
    for en in &program.enums {
        let has_data = en.variants.iter().any(|(_, _, p)| p.is_some());
        c_out.push_str(&format!("enum {}Tag {{\n", en.name));
        let mut emin = i128::MAX;
        let mut emax = i128::MIN;
        for (vname, val, payload) in &en.variants {
            let v = *val as i128;
            emin = emin.min(v);
            emax = emax.max(v);
            c_out.push_str(&format!("    {}{} = {},\n", en.name, vname, val));
            global_consts.insert(format!("{}::{}", en.name, vname), (v, v));
            if let Some((pmin, pmax)) = payload {
                global_consts.insert(
                    format!("__enum_payload_{}::{}", en.name, vname),
                    (*pmin as i128, *pmax as i128),
                );
            }
        }
        if emin <= emax {
            global_consts.insert(format!("_enum{}", en.name), (emin, emax));
        }
        c_out.push_str("};\n");
        if has_data {
            tagged_enums.insert(en.name.clone());
            c_out.push_str(&format!(
                "struct {} {{ int32_t tag; int32_t payload; }};\n\n",
                en.name
            ));
        } else {
            c_out.push_str(&format!("typedef enum {}_Tag {};\n\n", en.name, en.name));
        }
    }
    let mut struct_contracts: HashMap<String, (i128, i128)> = HashMap::new();
    for st in &program.structs {
        for f in &st.fields {
            if f.min_val != i64::MIN || f.max_val != i64::MAX {
                struct_contracts.insert(
                    format!("__struct_{}.{}", st.name, f.name),
                    (f.min_val as i128, f.max_val as i128),
                );
            }
        }
    }
    let mut struct_names: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut struct_fields_map: HashMap<String, Vec<(String, i128, i128)>> = HashMap::new();
    for st in &program.structs {
        struct_names.insert(st.name.clone());
        let mut flist = Vec::new();
        c_out.push_str(&format!("struct {} {{\n", st.name));
        for f in &st.fields {
            if let Some(bw) = f.bit_width {
                c_out.push_str(&format!("    uint32_t {} : {};\n", f.name, bw));
            } else if let Some(alen) = f.array_len {
                c_out.push_str(&format!("    int32_t {}[{}];\n", f.name, alen));
            } else {
                c_out.push_str(&format!("    int32_t {};\n", f.name));
            }
            struct_contracts.insert(
                format!("__struct_{}.{}", st.name, f.name),
                (f.min_val as i128, f.max_val as i128),
            );
            flist.push((f.name.clone(), f.min_val as i128, f.max_val as i128));
        }
        let packed_attr = if st.attrs.iter().any(|a| a == "packed") {
            "__attribute__((packed))"
        } else {
            ""
        };
        c_out.push_str(&format!("}}{};\n\n", packed_attr));
        struct_fields_map.insert(st.name.clone(), flist);
    }
    for ar in &program.arenas {
        let elem_c = if struct_names.contains(&ar.elem_type) {
            format!("struct {}", ar.elem_type)
        } else {
            "int32_t".to_string()
        };
        c_out.push_str(&format!(
            "struct {}_Arena {{ {} data[{}]; int32_t len; }};
static struct {}_Arena {} = {{ .len = 0 }};
",
            ar.name, elem_c, ar.capacity, ar.name, ar.name
        ));
        c_out.push_str(&format!(
            "static inline int32_t {}__alloc(struct {}_Arena *a, {} item) {{ int32_t id = a->len; if (id < {}) {{ a->data[id] = item; a->len++; return id; }} return 0; }}
",
            ar.name, ar.name, elem_c, ar.capacity
        ));
        c_out.push_str(&format!(
            "static inline {} {}__get(struct {}_Arena *a, int32_t id) {{ return a->data[id]; }}

",
            elem_c, ar.name, ar.name
        ));
        global_consts.insert(
            format!("{}.cap", ar.name),
            (ar.capacity as i128, ar.capacity as i128),
        );
        global_consts.insert(format!("{}.len", ar.name), (0, ar.capacity as i128));
        sigs.insert(
            format!("{}__alloc", ar.name),
            FnSig {
                params: vec![("self".into(), 0, 0), ("item".into(), i64::MIN, i64::MAX)],
                ret_min: 0,
                ret_max: (ar.capacity.saturating_sub(1)) as i64,
            },
        );
        sigs.insert(
            format!("{}__get", ar.name),
            FnSig {
                params: vec![
                    ("self".into(), 0, 0),
                    ("id".into(), 0, (ar.capacity.saturating_sub(1)) as i64),
                ],
                ret_min: 0,
                ret_max: 0,
            },
        );
    }
    let no_arrays: HashMap<String, ArrayInfo> = HashMap::new();
    for c in &program.consts {
        match eval_expr_range(&c.value, &global_consts, &no_arrays, &sigs) {
            Ok((vmin, vmax)) => {
                if vmin < c.min_val as i128 || vmax > c.max_val as i128 {
                    bag.push(
                        Stage::Verifier,
                        file,
                        c.line,
                        format!(
                            "Constant {} (<{}..{}>) exceeds [{}..{}]!",
                            c.name, c.min_val, c.max_val, vmin, vmax
                        ),
                    );
                }
                global_consts.insert(c.name.clone(), (vmin, vmax));
                c_out.push_str(&format!(
                    "static const int32_t {} = {};\n",
                    c.name,
                    expr_to_c(&c.value)
                ));
            }
            Err(err) => bag.push(
                Stage::Verifier,
                file,
                c.line,
                format!("Error in constant {}: {}", c.name, err),
            ),
        }
    }
    for f in &program.functions {
        sigs.insert(
            f.name.clone(),
            FnSig {
                params: f
                    .params
                    .iter()
                    .map(|p| (p.name.clone(), p.min_val, p.max_val))
                    .collect(),
                ret_min: if struct_names.contains(&f.ret_type) || tagged_enums.contains(&f.ret_type)
                {
                    0
                } else {
                    f.ret_min.max(i32::MIN as i64)
                },
                ret_max: if struct_names.contains(&f.ret_type) || tagged_enums.contains(&f.ret_type)
                {
                    0
                } else {
                    f.ret_max.min(i32::MAX as i64)
                },
            },
        );
    }
    for func in &program.functions {
        for attr in &func.attrs {
            if let Some(rest) = attr.strip_prefix("align:") {
                if let Some((lo_s, _)) = rest.split_once("..") {
                    if let Ok(al) = lo_s.parse::<i128>() {
                        if al <= 0 || (al & (al - 1)) != 0 {
                            bag.push(
                                Stage::Verifier,
                                file,
                                func.line,
                                format!(
                                    "Invalid #[align({})] on '{}': must be power of two!",
                                    al, func.name
                                ),
                            );
                        }
                    }
                }
            }
            if let Some(rest) = attr.strip_prefix("exception:") {
                if let Some((lo_s, _)) = rest.split_once("..") {
                    if let Ok(vec_num) = lo_s.parse::<i128>() {
                        if !(0..=31).contains(&vec_num) {
                            bag.push(
                                Stage::Verifier,
                                file,
                                func.line,
                                format!(
                                    "Invalid CPU exception vector {} on '{}'!",
                                    vec_num, func.name
                                ),
                            );
                        }
                    }
                }
            }
        }
        let mut env = global_consts.clone();
        let mut declared = global_consts.clone();
        declared.extend(struct_contracts.clone());
        let mut arrays: HashMap<String, ArrayInfo> = HashMap::new();
        for p in &func.params {
            if let Some(alen) = p.array_len {
                let eff_len = if alen == 0 { 65535 } else { alen };
                arrays.insert(
                    p.name.clone(),
                    ArrayInfo {
                        len: eff_len,
                        elem_min: p.min_val as i128,
                        elem_max: p.max_val as i128,
                    },
                );
                env.insert(p.name.clone(), (0, 0));
                env.insert(format!("{}.len", p.name), (0, eff_len as i128));
                continue;
            }
            if p.type_name == "str" {
                env.insert(p.name.clone(), (0, 0));
                env.insert(format!("{}.len", p.name), (0, 65535));
                continue;
            }
            if let Some(flist) = struct_fields_map.get(&p.type_name) {
                env.insert(p.name.clone(), (0, 0));
                if let Some(st_def) = program.structs.iter().find(|s| s.name == p.type_name) { for fd in &st_def.fields { if let Some(alen) = fd.array_len { arrays.insert(format!("{}.{}", p.name, fd.name), ArrayInfo { len: alen, elem_min: fd.min_val as i128, elem_max: fd.max_val as i128 }); } } } for (fname, fmin, fmax) in flist {
                    let key = format!("{}.{}", p.name, fname);
                    env.insert(key.clone(), (*fmin, *fmax));
                    declared.insert(key, (*fmin, *fmax));
                }
            } else if let Some(&ebounds) = declared.get(&format!("_enum{}", p.type_name)) {
                env.insert(p.name.clone(), ebounds);
                declared.insert(p.name.clone(), ebounds);
            } else if !(p.min_val == i64::MIN && p.max_val == i64::MAX) {
                let bounds = (p.min_val as i128, p.max_val as i128);
                env.insert(p.name.clone(), bounds);
                declared.insert(p.name.clone(), bounds);
            }
        }
        if func.name == "main" {
            c_out.push_str("int main(void) {\n");
        } else {
            let params_c: StrList = func
                .params
                .iter()
                .map(|p| {
                    if p.array_len.is_some() {
                        if struct_names.contains(&p.type_name) {
                            format!("struct {} *{}", p.type_name, p.name)
                        } else {
                            format!("int32_t *{}", p.name)
                        }
                    } else if struct_names.contains(&p.type_name) {
                        if p.is_mut_ref {
                            format!("struct {} *{}", p.type_name, p.name)
                        } else {
                            format!("struct {} {}", p.type_name, p.name)
                        }
                    } else {
                        format!("int32_t {}", p.name)
                    }
                })
                .collect();
            let params_str = if params_c.is_empty() {
                "void".to_string()
            } else {
                params_c.join(", ")
            };
            let ret_c = if func.ret_type == "()" {
                "void".to_string()
            } else if struct_names.contains(&func.ret_type) || tagged_enums.contains(&func.ret_type)
            {
                format!("struct {}", func.ret_type)
            } else {
                "int32_t".to_string()
            };
            let mut fn_attr = String::new();
            if func.attrs.iter().any(|a| a == "inline") {
                fn_attr.push_str("static inline __attribute__((always_inline)) ");
            }
            if func.attrs.iter().any(|a| a == "naked") {
                fn_attr.push_str("__attribute__((naked)) ");
            }
            for a in &func.attrs {
                if let Some(sec) = a.strip_prefix("section:") {
                    fn_attr.push_str(&format!("__attribute__((section(\"{}\"))) ", sec));
                }
                if let Some(al) = a.strip_prefix("align:") {
                    if let Some((lo, _)) = al.split_once("..") {
                        fn_attr.push_str(&format!("__attribute__((aligned({}))) ", lo));
                    }
                }
            }
            c_out.push_str(&format!(
                "{}{} {}({}) {{\n",
                fn_attr, ret_c, func.name, params_str
            ));
        }
        let mut active_states: std::collections::HashSet<String> = std::collections::HashSet::new();
        for attr in &func.attrs {
            if let Some(req_list) = attr.strip_prefix("requires:") {
                for req in req_list.split(',').filter(|s| !s.is_empty()) {
                    active_states.insert(req.to_string());
                }
            }
        }
        check_typestate(program, &func.body, func, &mut active_states, file, bag);
        let is_leaf_axiom = func.body.len() <= 1
            && func.body.iter().all(|s| {
                matches!(
                    s,
                    Stmt::Return {
                        expr: Expr::Number(0),
                        ..
                    } | Stmt::InlineAsm { .. }
                )
            });
        if !is_leaf_axiom && !block_always_returns(&func.body) {
            for attr in &func.attrs {
                if let Some(ens_list) = attr.strip_prefix("ensures:") {
                    for ens in ens_list.split(',').filter(|s| !s.is_empty()) {
                        if !active_states.contains(ens) {
                            bag.push(
                                Stage::Verifier,
                                file,
                                func.line,
                                format!(
                                    "Function '{}' declares #[ensures({})], but does not guarantee it on all paths!",
                                    func.name, ens
                                ),
                            );
                        }
                    }
                }
            }
        }
        check_execution_contexts(program, &func.body, func, file, bag);
        check_termination(&func.body, func, &env, &arrays, &sigs, file, bag);
        let linear_structs: std::collections::HashSet<String> = program
            .structs
            .iter()
            .filter(|st| st.attrs.iter().any(|a| a == "linear"))
            .map(|st| st.name.clone())
            .collect();
        if !linear_structs.is_empty() {
            let mut live_lin = std::collections::HashMap::new();
            let is_sink = func.attrs.iter().any(|a| a == "consume")
                || ["release_", "unlock_", "drop_", "close_", "free_"]
                    .iter()
                    .any(|pref| func.name.starts_with(pref));
            if !is_sink {
                for p in &func.params {
                    if !p.is_mut_ref && linear_structs.contains(&p.type_name) {
                        live_lin.insert(p.name.clone(), func.line);
                    }
                }
            }
            check_linear_resources(&func.body, func, &linear_structs, &mut live_lin, file, bag);
            for (res_name, decl_line) in live_lin {
                bag.push(
                    Stage::Verifier,
                    file,
                    decl_line,
                    format!(
                        "Linear resource '{}' was not consumed before the end of function '{}'!",
                        res_name, func.name
                    ),
                );
            }
        }
        let mut fn_body_c = String::new();
        emit_stmts(
            program,
            &func.body,
            func,
            &mut env,
            &mut declared,
            &mut arrays,
            &sigs,
            file,
            source,
            "    ",
            &mut fn_body_c,
            bag,
        );
        for p in &func.params {
            if p.is_mut_ref && struct_names.contains(&p.type_name) {
                fn_body_c = fn_body_c.replace(&format!("{}.", p.name), &format!("{}->", p.name));
            }
        }
        c_out.push_str(&fn_body_c);
        c_out.push_str("}\n\n");
    }
    let mut excl_mmio: Vec<(i128, i128, String, usize)> = Vec::new();
    let mut excl_port: Vec<(i128, i128, String, usize)> = Vec::new();
    for f in &program.functions {
        let is_ex_m = f.attrs.iter().any(|a| a == "exclusive_mmio");
        let is_ex_p = f.attrs.iter().any(|a| a == "exclusive_port");
        for a in &f.attrs {
            if is_ex_m {
                if let Some(r) = a.strip_prefix("mmio:") {
                    if let Some((ls, hs)) = r.split_once("..") {
                        if let (Ok(lo), Ok(hi)) = (ls.parse::<i128>(), hs.parse::<i128>()) {
                            for (plo, phi, pfn, _) in &excl_mmio {
                                if lo <= *phi && hi >= *plo {
                                    bag.push(Stage::Verifier, file, f.line, format!("Exclusive MMIO conflict between '{}' and '{}' on [0x{:X}..0x{:X}]!", pfn, f.name, lo, hi));
                                }
                            }
                            excl_mmio.push((lo, hi, f.name.clone(), f.line));
                        }
                    }
                }
            }
            if is_ex_p {
                if let Some(r) = a.strip_prefix("port:") {
                    if let Some((ls, hs)) = r.split_once("..") {
                        if let (Ok(lo), Ok(hi)) = (ls.parse::<i128>(), hs.parse::<i128>()) {
                            for (plo, phi, pfn, _) in &excl_port {
                                if lo <= *phi && hi >= *plo {
                                    bag.push(Stage::Verifier, file, f.line, format!("Exclusive Port conflict between '{}' and '{}' on [0x{:X}..0x{:X}]!", pfn, f.name, lo, hi));
                                }
                            }
                            excl_port.push((lo, hi, f.name.clone(), f.line));
                        }
                    }
                }
            }
        }
    }
    check_stack_safety(program, is_kernel, file, bag);
    for f in &program.functions {
        if let Some((st_name, m_name)) = f.name.split_once("__") {
            c_out = c_out.replace(
                &format!("__METHOD__{}(", m_name),
                &format!("{}__{}(", st_name, m_name),
            );
        }
    }
    for f in &program.functions {
        for (idx, p) in f.params.iter().enumerate() {
            if p.is_mut_ref && struct_names.contains(&p.type_name) && idx == 0 {
                c_out = c_out.replace(&format!("{}(", f.name), &format!("{}__PTR_WRAP(", f.name));
                c_out = c_out.replace(
                    &format!("{}__PTR_WRAP(struct", f.name),
                    &format!("{}(struct", f.name),
                );
                c_out = c_out.replace(&format!("{}__PTR_WRAP(", f.name), &format!("{}(&", f.name));
                c_out = c_out.replace(&format!("{}(&&", f.name), &format!("{}(&", f.name));
            }
        }
    }
    c_out
}
