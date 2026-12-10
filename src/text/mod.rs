//! Text transformations: ANSI stripping and rendering, field tokenization and `--nth` /
//! `--with-nth` evaluation, and `--preview` / `--bind` placeholder expansion.

pub mod ansi;
pub mod fields;
pub mod placeholder;

#[cfg(test)]
mod ansi_tests;
#[cfg(test)]
mod fields_tests;
#[cfg(test)]
mod placeholder_tests;
