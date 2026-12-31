use miette::{Diagnostic, Report};
use std::error::Error;

/// miette's trait of this name, for errors without an error code.
///
/// miette's takes any error, and from a [`Diagnostic`] it keeps the message alone: the code
/// is lost, and the exit status that goes by it. Here such an error has two
/// implementations, so the compiler can't infer `Kind` and refuses the call.
/// [`Report::new`] keeps the code.
///
/// ```
/// use aube::diagnostic::IntoDiagnostic;
///
/// assert!(std::fs::read("").into_diagnostic().is_err());
/// ```
///
/// ```compile_fail
/// use aube::diagnostic::IntoDiagnostic;
///
/// aube_manifest::PackageJson::from_path("".as_ref()).into_diagnostic();
/// ```
///
/// ```
/// let read = aube_manifest::PackageJson::from_path("".as_ref());
/// assert!(read.map_err(miette::Report::new).is_err());
/// ```
#[diagnostic::on_unimplemented(
    note = "an error with a code needs `.map_err(miette::Report::new)`, which keeps the code"
)]
pub trait IntoDiagnostic<T, Kind> {
    fn into_diagnostic(self) -> miette::Result<T>;
}

/// The `Kind` of any error.
pub struct Plain;

/// The `Kind` that an error with a code has too.
pub struct Coded;

impl<T, E: Error + Send + Sync + 'static> IntoDiagnostic<T, Plain> for Result<T, E> {
    #[expect(clippy::disallowed_methods, reason = "a coded error can't get here")]
    fn into_diagnostic(self) -> miette::Result<T> {
        miette::IntoDiagnostic::into_diagnostic(self)
    }
}

impl<T, E: Diagnostic + Send + Sync + 'static> IntoDiagnostic<T, Coded> for Result<T, E> {
    fn into_diagnostic(self) -> miette::Result<T> {
        self.map_err(Report::new)
    }
}
