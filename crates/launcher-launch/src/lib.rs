//! Launch engine.
//!
//! Builds the classpath, expands Mojang argument templates, prepares the child
//! environment and owns the game process, including log capture and exit
//! reporting. The UI never spawns a process itself.

#![forbid(unsafe_code)]
#![warn(missing_docs)]
