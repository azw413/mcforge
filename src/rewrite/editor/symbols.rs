//! Symbol and function lookups.

use super::*;

impl BinaryEditor {
    /// Iterate over symbols defined in the lifted text section.
    /// Useful for "edit every function in `.text`" workflows.
    /// Panics if no text section has been lifted.
    /// The symbols defined in the lifted section ([`EditError::NoTextLifted`]
    /// if nothing is lifted).
    pub fn symbols_in_section(&self) -> Result<impl Iterator<Item = &Symbol> + '_, EditError> {
        let id = self
            .text
            .as_ref()
            .ok_or(EditError::NoTextLifted)?
            .section_id();
        Ok(self
            .binary
            .container
            .symbols
            .iter()
            .filter(move |s| s.section == Some(id) && !s.is_undefined))
    }
}

impl BinaryState {
    /// Define a local symbol at `addr` in `section` (Function if `func`, else
    /// Object) and return its id. Used to label artifacts placed into `.text`
    /// holes so other edits can reference them by symbol.
    pub(super) fn define_text_symbol(
        &mut self,
        name: &str,
        addr: u64,
        size: u64,
        func: bool,
        section: SectionId,
    ) -> SymbolId {
        let id = SymbolId(self.container.symbols.len());
        self.container.symbols.push(crate::container::Symbol {
            id,
            name: name.to_string(),
            address: addr,
            size,
            kind: if func {
                SymbolKind::Function
            } else {
                SymbolKind::Object
            },
            binding: crate::container::SymbolBinding::Local,
            section: Some(section),
            is_undefined: false,
            flags: None,
        });
        id
    }

    /// Look up a symbol by name. Returns the first defined or
    /// undefined symbol whose name matches exactly.
    ///
    /// Useful to translate "function name in source" into the
    /// [`Target::Symbol`] form the rewriter wants. Many platforms
    /// prefix C symbols (e.g., Mach-O underscoring); the lookup
    /// is exact-match — pass the symbol name as it appears in the
    /// container's symbol table.
    /// The symbol called `name`, defined or imported, including symbols this
    /// editor has added. [`EditError::SymbolNotFound`] if there is none.
    pub fn symbol_by_name(&self, name: &str) -> Result<SymbolId, EditError> {
        self.container
            .symbols
            .iter()
            .find(|s| s.name == name)
            .map(|s| s.id)
            .ok_or_else(|| EditError::SymbolNotFound(name.to_string()))
    }

    /// Address of `id`'s symbol after any layout the editor
    /// has performed up to this point. Used by callers that
    /// `add_function` / `add_initialiser` and need to know
    /// where the new code landed (e.g. to record a runtime
    /// trap address derived from the body's vaddr).
    /// The address of a symbol (0 for an import).
    pub fn symbol_address(&self, id: SymbolId) -> u64 {
        self.container.symbol(id).address
    }

    /// `id`'s symbol as laid out so far: address, size, kind and section.
    /// For code the editor placed ([`Self::add_function_from_plan`], a
    /// placement into freed holes), `size` is the emitted byte count, so
    /// callers can record exactly where each placed body lives.
    pub fn symbol(&self, id: SymbolId) -> &Symbol {
        self.container.symbol(id)
    }

    /// Look up a function symbol by name. Stricter than
    /// [`Self::symbol_by_name`]: only matches `STT_FUNC`-kind
    /// symbols. Useful when redirecting calls to disambiguate
    /// from same-named data symbols (rare but possible on some
    /// platforms).
    /// The function symbol called `name`, defined or imported.
    /// [`EditError::SymbolNotFound`] if there is none.
    pub fn function_by_name(&self, name: &str) -> Result<SymbolId, EditError> {
        self.container
            .symbols
            .iter()
            .find(|s| s.name == name && s.kind == SymbolKind::Function)
            .map(|s| s.id)
            .ok_or_else(|| EditError::SymbolNotFound(name.to_string()))
    }

    /// Address of the *defined* function symbol with this name,
    /// if any. Skips undefined / extern symbols (which have no
    /// address in this binary). For binaries with at most one
    /// defined `STT_FUNC` per name (the common case) this is the
    /// natural "where does foo live?" lookup.
    /// The address of the function defined as `name` (not an import).
    /// [`EditError::SymbolNotFound`] if there is none.
    pub fn function_address(&self, name: &str) -> Result<u64, EditError> {
        self.container
            .symbols
            .iter()
            .find(|s| s.name == name && s.kind == SymbolKind::Function && !s.is_undefined)
            .map(|s| s.address)
            .ok_or_else(|| EditError::SymbolNotFound(name.to_string()))
    }
}
