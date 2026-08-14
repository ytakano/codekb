//! [`QueryService::get_symbol`] (OBJECTIVE C.2).

use crate::error::QueryError;
use crate::response::Response;
use crate::service::QueryService;
use crate::symbol::{SessionSymbol, SymbolDetails};

impl QueryService {
    /// Returns full detail for one norm symbol: its [`crate::SymbolRef`],
    /// stable key, and every per-build-context session symbol backing it.
    ///
    /// # Errors
    ///
    /// Returns [`QueryError::UnknownNormId`] if `norm_id` does not exist in
    /// this snapshot, and [`QueryError::Internal`] if a session symbol
    /// recorded in the norm map has no matching row in this snapshot's
    /// symbol table (snapshot corruption; never a normal runtime
    /// condition).
    pub fn get_symbol(&self, norm_id: u32) -> Result<Response<SymbolDetails>, QueryError> {
        let norm = self.norm(norm_id)?;
        let symbol = self.symbol_ref(norm_id)?;
        let stable_key = norm.stable_key.clone();

        let mut sessions = Vec::new();
        for &session_id in self.norm_to_sessions.get(&norm_id).into_iter().flatten() {
            let placement = self.session_placement(session_id).map_err(|_| {
                QueryError::Internal(format!(
                    "session symbol {session_id:?} of norm id {norm_id} is missing from the symbol table"
                ))
            })?;
            sessions.push(SessionSymbol {
                build_context: placement.build_context.0,
                visibility: placement.visibility,
                definition: placement.definition.map(|span| self.source_location(span)),
            });
        }
        sessions.sort_by_key(|session| session.build_context);

        let details = SymbolDetails {
            symbol,
            stable_key,
            sessions,
        };
        Ok(self.wrap(details, Vec::new(), false, Vec::new()))
    }
}
