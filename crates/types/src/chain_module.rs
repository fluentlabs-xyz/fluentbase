//! What the chain asks of the rWasm that it stores, by the way that brought it in: whoever compiles
//! a module and whoever admits one take it from here.
use crate::{
    import_linker_v1_preview, is_engine_metered_precompile, is_execute_using_system_runtime,
    Address, STATE_DEPLOY, STATE_MAIN,
};
use core::fmt;
use rwasm::{
    v2::{
        Compiled, Entry, EntryType, Error, FuelConfig, HostSchedule, Metering, Module, Source,
        WasmType,
    },
    TrapCode, ValType, N_DEFAULT_MAX_CODE_LEN, N_DEFAULT_MAX_MEMORY_PAGES,
    N_MAX_ALLOWED_MEMORY_PAGES,
};

/// The places of `deploy` and `main` among the entries of a module of the chain.
const ENTRY_DEPLOY: usize = 0;
const ENTRY_MAIN: usize = 1;

/// The names of the entries, each with the types that its function can have.
type Entries = [(&'static str, &'static [EntryType<'static>]); 2];

/// Whether the module of a contract that a user deploys carries the Wasm that it was compiled from.
///
/// Those of the genesis and of an upgrade always do: a node with Wasmtime runs the Wasm of a system
/// runtime, and the upgrade tool sends that of a release.
const SOURCE_OF_DEPLOYMENTS: Source = Source::Included;

const NOTHING: EntryType = (&[], &[]);
const STATUS: &[WasmType] = &[WasmType::I32];
/// `main` of a system runtime, as Rust exports it: it takes `argc` and `argv`.
const RUNTIME_MAIN: EntryType = (&[WasmType::I32, WasmType::I32], STATUS);
const RUNTIME_DEPLOY: EntryType = (&[], STATUS);

/// A contract tells how it ends through the host.
const CONTRACT_ENTRIES: &Entries = &[("deploy", &[NOTHING]), ("main", &[NOTHING])];

/// A system runtime returns a status. Some have a `deploy` that returns none: nothing is deployed
/// through them, and a call that asks for it fails, see [`entry_with_status`].
const RUNTIME_ENTRIES: &Entries = &[
    ("deploy", &[RUNTIME_DEPLOY, NOTHING]),
    ("main", &[RUNTIME_MAIN]),
];

/// The place among the entries of a module of the function that serves `state`; `None` for a state
/// that the chain does not have.
pub const fn entry_of_state(state: u32) -> Option<usize> {
    match state {
        STATE_DEPLOY => Some(ENTRY_DEPLOY),
        STATE_MAIN => Some(ENTRY_MAIN),
        _ => None,
    }
}

/// The name that the function of an entry is exported under.
pub const fn entry_name(entry: usize) -> &'static str {
    CONTRACT_ENTRIES[entry].0
}

/// [`entry_of_state`] for a system runtime, if `module` has a function there that takes what the
/// host gives it and returns a status.
pub fn entry_with_status(module: &Module, state: u32) -> Option<usize> {
    let entry = entry_of_state(state)?;
    let with_status = match entry {
        ENTRY_DEPLOY => RUNTIME_DEPLOY,
        _ => RUNTIME_MAIN,
    };
    (entry_type(module, entry)? == with_status).then_some(entry)
}

/// The type of the function of an entry, or `None` where the module has none.
fn entry_type(module: &Module, entry: usize) -> Option<EntryType<'_>> {
    let function = (*module.entries().get(entry)?)?;
    let function = &module.functions()[function as usize];
    let signature = &module.signatures()[usize::from(function.signature())];
    Some((signature.params(), signature.results()))
}

/// What a module of one kind is compiled with, and held to where it is admitted.
struct Rules {
    entries: &'static Entries,
    /// Whether nothing works without `main`. A contract without it does nothing when it is called.
    needs_main: bool,
    page_limit: u32,
    fuel: Option<FuelConfig>,
    source: Source,
}

impl Rules {
    /// Those of a contract that a user deploys: it pays for all that it does.
    const DEPLOYED: Self = Self {
        entries: CONTRACT_ENTRIES,
        needs_main: false,
        page_limit: N_DEFAULT_MAX_MEMORY_PAGES,
        fuel: Some(FuelConfig {
            bulk_operations: true,
            params_and_locals: true,
            host_schedules: true,
        }),
        source: SOURCE_OF_DEPLOYMENTS,
    };

    /// Those of a contract that the genesis or an upgrade puts at `address`. It charges nothing by
    /// itself, but for the runtimes that charge no fuel on their own: these pay for their
    /// operators.
    fn installed(address: &Address) -> Self {
        let is_system_runtime = is_execute_using_system_runtime(address);
        let (entries, page_limit) = if is_system_runtime {
            (RUNTIME_ENTRIES, N_MAX_ALLOWED_MEMORY_PAGES)
        } else {
            (CONTRACT_ENTRIES, N_DEFAULT_MAX_MEMORY_PAGES)
        };
        Self {
            entries,
            needs_main: is_system_runtime,
            page_limit,
            fuel: is_engine_metered_precompile(address).then_some(FuelConfig {
                bulk_operations: false,
                params_and_locals: false,
                host_schedules: false,
            }),
            source: Source::Included,
        }
    }

    fn compile(self, wasm: &[u8]) -> Result<Compiled, Error> {
        Module::compile(
            wasm,
            Entry::Typed(self.entries),
            self.page_limit,
            N_DEFAULT_MAX_CODE_LEN,
            &import_linker_v1_preview(),
            self.fuel,
            self.source,
        )
    }
}

/// Compiles the Wasm of a contract that a user deploys.
///
/// # Errors
///
/// Those of [`Module::compile`].
pub fn compile_wasm_to_rwasm(wasm: &[u8]) -> Result<Compiled, Error> {
    Rules::DEPLOYED.compile(wasm)
}

/// Compiles the Wasm of a contract that the genesis or an upgrade puts at `address`, which is that
/// of a system runtime or not.
///
/// # Errors
///
/// Those of [`Module::compile`].
pub fn compile_rwasm_maybe_system(address: &Address, wasm: &[u8]) -> Result<Compiled, Error> {
    Rules::installed(address).compile(wasm)
}

/// Why a module is not one that an upgrade can put at an address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotAdmitted {
    /// It has another number of entries than a module of the chain.
    EntryCount(usize),
    /// The function of this entry has another type than the host calls it with.
    EntryType(&'static str),
    /// A system runtime without this entry, which it has to have.
    MissingEntry(&'static str),
    /// It charges fuel in another way than the contract at the address does.
    Metering(Metering),
    /// Its memory can grow above the limit of the address.
    PageLimit(u32),
    /// The host has no function of this id, or one of another type.
    Import(u32),
    /// A call of the host function of this id has a price.
    ImportPrice(u32),
    /// It ends with this trap when it is instantiated.
    Instantiation(TrapCode),
}

impl fmt::Display for NotAdmitted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EntryCount(count) => write!(f, "the module has {count} entries, not two"),
            Self::EntryType(name) => write!(f, "`{name}` has another type than the host calls"),
            Self::MissingEntry(name) => write!(f, "the runtime has no `{name}`"),
            Self::Metering(metering) => {
                write!(
                    f,
                    "the module charges fuel as {metering:?}, not as its address does"
                )
            }
            Self::PageLimit(pages) => write!(f, "a memory of {pages} pages is above the limit"),
            Self::Import(id) => write!(f, "the host has no function {id} of this type"),
            Self::ImportPrice(id) => write!(f, "a call of the host function {id} has a price"),
            Self::Instantiation(code) => write!(f, "the module does not start: {code}"),
        }
    }
}

impl core::error::Error for NotAdmitted {}

/// Holds a module that the genesis or an upgrade puts at `address` to the rules of that address.
/// The module alone decides, so every node gives the same answer.
///
/// A module that says that it is metered and holds no charge passes: whoever can replace a contract
/// of the chain compiles it himself.
///
/// # Errors
///
/// The first rule that the module breaks.
pub fn admit_rwasm_maybe_system(address: &Address, module: &Module) -> Result<(), NotAdmitted> {
    let rules = Rules::installed(address);
    if module.entries().len() != rules.entries.len() {
        return Err(NotAdmitted::EntryCount(module.entries().len()));
    }
    for (entry, &(name, types)) in rules.entries.iter().enumerate() {
        match entry_type(module, entry) {
            Some(given) if !types.contains(&given) => return Err(NotAdmitted::EntryType(name)),
            None if entry == ENTRY_MAIN && rules.needs_main => {
                return Err(NotAdmitted::MissingEntry(name))
            }
            Some(_) | None => {}
        }
    }
    let metering = match rules.fuel {
        None => Metering::Off,
        Some(_) => Metering::Operators,
    };
    if module.metering() != metering {
        return Err(NotAdmitted::Metering(module.metering()));
    }
    let page_limit = module.memory().page_limit;
    if page_limit > rules.page_limit {
        return Err(NotAdmitted::PageLimit(page_limit));
    }
    let linker = import_linker_v1_preview();
    for import in module.imports() {
        let signature = &module.signatures()[usize::from(import.signature)];
        let is_of_the_host = linker
            .resolve_by_func_idx(import.id)
            .is_some_and(|function| {
                are_types(signature.params(), function.params)
                    && are_types(signature.results(), function.result)
            });
        if !is_of_the_host {
            return Err(NotAdmitted::Import(import.id));
        }
        if import.params_cost != 0 || import.schedule != HostSchedule::None {
            return Err(NotAdmitted::ImportPrice(import.id));
        }
    }
    match module.instantiation_trap() {
        Some(code) => Err(NotAdmitted::Instantiation(code)),
        None => Ok(()),
    }
}

/// Whether the types of a module are those that the linker names, which are numbers.
fn are_types(types: &[WasmType], expected: &[ValType]) -> bool {
    types.len() == expected.len()
        && types.iter().zip(expected).all(|types| {
            matches!(
                types,
                (WasmType::I32, ValType::I32)
                    | (WasmType::I64, ValType::I64)
                    | (WasmType::F32, ValType::F32)
                    | (WasmType::F64, ValType::F64)
            )
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{SysFuncIdx, PRECOMPILE_EVM_RUNTIME, PRECOMPILE_WASM_RUNTIME};
    use alloc::{format, string::String, vec::Vec};
    use rwasm::{ImportLinker, ImportName, SyscallFuelParams};

    /// An address of the chain without a system runtime.
    const CONTRACT: Address = Address::ZERO;
    const RUNTIME: Address = PRECOMPILE_EVM_RUNTIME;
    const METERED_RUNTIME: Address = PRECOMPILE_WASM_RUNTIME;

    fn wasm(fields: &str) -> Vec<u8> {
        wat::parse_str(format!("(module {fields})")).unwrap()
    }

    fn main_of(address: Address) -> &'static str {
        match is_execute_using_system_runtime(&address) {
            true => r#"(func (export "main") (param i32 i32) (result i32) i32.const 0)"#,
            false => r#"(func (export "main"))"#,
        }
    }

    /// Compiles as an upgrade does, but for what a test makes otherwise.
    struct Make {
        address: Address,
        entries: Option<Entry<'static>>,
        page_limit: Option<u32>,
        linker: Option<ImportLinker>,
        fuel: Option<Option<FuelConfig>>,
    }

    impl Make {
        fn at(address: Address) -> Self {
            Self {
                address,
                entries: None,
                page_limit: None,
                linker: None,
                fuel: None,
            }
        }

        fn admit(self, fields: &str) -> Result<(), NotAdmitted> {
            let rules = Rules::installed(&self.address);
            let linker = self
                .linker
                .unwrap_or_else(|| ImportLinker::clone(&import_linker_v1_preview()));
            let compiled = Module::compile(
                &wasm(fields),
                self.entries.unwrap_or(Entry::Typed(rules.entries)),
                self.page_limit.unwrap_or(rules.page_limit),
                N_DEFAULT_MAX_CODE_LEN,
                &linker,
                self.fuel.unwrap_or(rules.fuel),
                Source::Included,
            );
            admit_rwasm_maybe_system(&self.address, &compiled.unwrap().module)
        }
    }

    #[test]
    fn a_deployed_contract_pays_for_all_and_an_installed_one_for_what_its_address_says() {
        let wasm = |address| {
            let mut wasm = wasm(&format!(
                r#"(import "fluentbase_v1preview" "_write" (func (param i32 i32)))
                    (memory 1) {}"#,
                main_of(address)
            ));
            // a custom section `input` with the constructor params `abc`
            wasm.extend([0, 9, 5]);
            wasm.extend(*b"inputabc");
            wasm
        };
        let deployed = compile_wasm_to_rwasm(&wasm(CONTRACT)).unwrap();
        assert_eq!(deployed.module.metering(), Metering::OperatorsAndBulk);
        assert!(deployed.module.imports()[0].params_cost > 0);
        assert_eq!(deployed.module.memory().page_limit, 1_024);
        assert_eq!(deployed.module.source(), Some(&wasm(CONTRACT)[..]));
        assert_eq!(deployed.constructor_params, b"abc");

        for (address, metering, page_limit) in [
            (CONTRACT, Metering::Off, 1_024),
            (RUNTIME, Metering::Off, 32_768),
            (METERED_RUNTIME, Metering::Operators, 32_768),
        ] {
            let wasm = wasm(address);
            let installed = compile_rwasm_maybe_system(&address, &wasm).unwrap();
            let module = &installed.module;
            assert_eq!(module.metering(), metering, "{address}");
            assert_eq!(module.memory().page_limit, page_limit, "{address}");
            assert_eq!(module.source(), Some(&wasm[..]));
            assert_eq!(admit_rwasm_maybe_system(&address, module), Ok(()));
        }
        assert_eq!(
            admit_rwasm_maybe_system(&CONTRACT, &deployed.module),
            Err(NotAdmitted::Metering(Metering::OperatorsAndBulk))
        );
    }

    #[test]
    fn the_entries_are_those_that_the_host_calls() {
        let func =
            |name: &str, ty: &str, code: &str| format!(r#"(func (export "{name}") {ty} {code})"#);
        let main = String::from(main_of(RUNTIME));
        let returned = "(param i32 i32) (result i32)";
        for (address, fields, expected) in [
            (CONTRACT, String::new(), Ok(())),
            (CONTRACT, func("deploy", "", ""), Ok(())),
            (CONTRACT, main.clone(), Err(NotAdmitted::EntryType("main"))),
            (
                CONTRACT,
                func("deploy", "(param i32)", ""),
                Err(NotAdmitted::EntryType("deploy")),
            ),
            (RUNTIME, main.clone(), Ok(())),
            (
                RUNTIME,
                main.clone() + &func("deploy", "(result i32)", "i32.const 0"),
                Ok(()),
            ),
            (RUNTIME, main.clone() + &func("deploy", "", ""), Ok(())),
            (
                RUNTIME,
                main.clone() + &func("deploy", returned, "i32.const 0"),
                Err(NotAdmitted::EntryType("deploy")),
            ),
            (
                RUNTIME,
                String::new(),
                Err(NotAdmitted::MissingEntry("main")),
            ),
            (
                RUNTIME,
                func("main", "(result i32)", "i32.const 0"),
                Err(NotAdmitted::EntryType("main")),
            ),
            (
                RUNTIME,
                func("main", "(param i32 i32) (result i64)", "i64.const 0"),
                Err(NotAdmitted::EntryType("main")),
            ),
        ] {
            // a compiler that knows neither type
            const TYPES: &[EntryType] = &[
                NOTHING,
                RUNTIME_MAIN,
                RUNTIME_DEPLOY,
                (&[WasmType::I32], &[]),
                (&[WasmType::I32, WasmType::I32], &[WasmType::I64]),
            ];
            let entries = Entry::Typed(&[("deploy", TYPES), ("main", TYPES)]);
            let make = Make {
                entries: Some(entries),
                ..Make::at(address)
            };
            assert_eq!(make.admit(&fields), expected, "{fields} at {address}");
        }
    }

    #[test]
    fn a_module_that_breaks_a_rule_is_refused_for_it() {
        const OPERATORS: FuelConfig = FuelConfig {
            bulk_operations: false,
            params_and_locals: false,
            host_schedules: false,
        };
        const NAME: &str = "f";
        let linker = |id: u32, params, fuel| {
            let mut linker = ImportLinker::default();
            linker.insert_function(ImportName::new("host", NAME), id, fuel, params, &[]);
            Some(linker)
        };
        let import = |params| format!(r#"(import "host" "{NAME}" (func (param {params})))"#);
        let write = SysFuncIdx::WRITE_OUTPUT as u32;
        const FREE: SyscallFuelParams = SyscallFuelParams::None;
        for address in [CONTRACT, RUNTIME, METERED_RUNTIME] {
            let make = || Make::at(address);
            let main = main_of(address);
            let is_metered = address == METERED_RUNTIME;

            let one_entry = Make {
                entries: Some(Entry::AnyOf(&["other"])),
                ..make()
            };
            assert_eq!(one_entry.admit(main), Err(NotAdmitted::EntryCount(1)));

            let (fuel, metering) = match is_metered {
                true => (None, Metering::Off),
                false => (Some(OPERATORS), Metering::Operators),
            };
            let metered = Make {
                fuel: Some(fuel),
                ..make()
            };
            assert_eq!(metered.admit(main), Err(NotAdmitted::Metering(metering)));

            let large = Make {
                page_limit: Some(1_025),
                ..make()
            };
            let expected = match address {
                CONTRACT => Err(NotAdmitted::PageLimit(1_025)),
                _ => Ok(()),
            };
            assert_eq!(large.admit(&format!("(memory 1) {main}")), expected);

            for (id, params, expected) in [
                (write, "i32 i32", Ok(())),
                (write, "i32 i64", Err(NotAdmitted::Import(write))),
                (write, "i32", Err(NotAdmitted::Import(write))),
                (0xffff, "i32 i32", Err(NotAdmitted::Import(0xffff))),
            ] {
                let types: &'static [ValType] = match params {
                    "i32 i32" => &[ValType::I32, ValType::I32],
                    "i32 i64" => &[ValType::I32, ValType::I64],
                    _ => &[ValType::I32],
                };
                let make = Make {
                    linker: linker(id, types, FREE),
                    ..make()
                };
                let fields = format!("{} {main}", import(params));
                assert_eq!(make.admit(&fields), expected, "{id} {params}");
            }

            let outside = format!(r#"(memory 1) (data (i32.const 65536) "x") {main}"#);
            assert_eq!(
                make().admit(&outside),
                Err(NotAdmitted::Instantiation(TrapCode::MemoryOutOfBounds))
            );
        }

        // only a module that is metered can hold a price
        let params: &[ValType] = &[ValType::I32, ValType::I32];
        for (fuel, config) in [
            (
                SyscallFuelParams::Const(5),
                FuelConfig {
                    host_schedules: true,
                    ..OPERATORS
                },
            ),
            (
                FREE,
                FuelConfig {
                    params_and_locals: true,
                    ..OPERATORS
                },
            ),
        ] {
            let make = Make {
                linker: linker(write, params, fuel),
                fuel: Some(Some(config)),
                ..Make::at(METERED_RUNTIME)
            };
            let fields = format!("{} {}", import("i32 i32"), main_of(METERED_RUNTIME));
            let expected = Err(NotAdmitted::ImportPrice(write));
            assert_eq!(make.admit(&fields), expected);
        }
    }
}
