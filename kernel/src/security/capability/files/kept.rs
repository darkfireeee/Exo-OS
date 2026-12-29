//! The list of a program, for the kernel that comes after this one (`exophoenix/heritage/`), in plain words.

use crate::memory::utils::map::Set;
use alloc::sync::Arc;
use alloc::vec::Vec;

use super::{Files, State, Token, NAME};
use crate::exophoenix::heritage::{pack, unpack};
use crate::process::core::pcb::ProcessControlBlock;
use crate::security::capability::rights::Rights;

const SEALED: u64 = 1;
const SILENT: u64 = 2;

fn words_of(bytes: &[u8]) -> impl Iterator<Item = u64> + '_ {
    bytes.as_chunks::<8>().0.iter().map(|word| u64::from_le_bytes(*word))
}

fn put(out: &mut Vec<u64>, bytes: &[u8]) {
    out.extend(pack(bytes));
}

/// All that a program has, whoever it has it from: the next kernel does not know who has started whom. `None`: it is not limited.
pub fn to_be_kept(pcb: &ProcessControlBlock) -> Option<Vec<u64>> {
    pcb.given_files.lock().clone().map(|files| write(&files))
}

fn write(files: &Files) -> Vec<u64> {
    let mut out = Vec::new();
    {
        let state = files.state.lock();
        out.push(if state.is_sealed { SEALED } else { 0 } | if state.is_silent { SILENT } else { 0 });
        out.extend(words_of(&state.code).chain(words_of(&state.last)).chain(words_of(&state.name)));
    }
    let (mut tokens, mut refused, mut made) = (Vec::new(), Vec::new(), Set::new());
    for source in files.sources() {
        let state = source.state.lock();
        for token in state.tokens.iter().filter(|token| !tokens.contains(*token)).cloned().collect::<Vec<_>>() {
            tokens.push(token);
        }
        made.extend(state.made.iter().copied());
    }
    // What a person has said no to, to this one or to one before it.
    for source in files.chain() {
        refused.extend(source.state.lock().refused.iter().cloned());
    }
    out.push(tokens.len() as u64);
    for token in &tokens {
        out.push(u64::from(token.rights.bits()) << 1 | u64::from(token.is_folder));
        put(&mut out, &token.path);
    }
    out.push(refused.len() as u64);
    refused.iter().for_each(|path| put(&mut out, path));
    out.push(made.len() as u64);
    out.extend(made);
    out
}

/// Gives it back. Without a list that can be read, the program has the files that it has opened, and no other.
pub fn take_back(pcb: &ProcessControlBlock, words: &[u64]) {
    let files = Files::new(None);
    *files.state.lock() = read(words).unwrap_or_else(|| State { is_sealed: true, ..State::default() });
    *pcb.given_files.lock() = Some(Arc::new(files));
}

fn read(words: &[u64]) -> Option<State> {
    let mut words = words.iter().copied();
    let mut state = State::default();
    let flags = words.next()?;
    (state.is_sealed, state.is_silent) = (flags & SEALED != 0, flags & SILENT != 0);
    let mut fill = |bytes: &mut [u8]| {
        bytes.as_chunks_mut::<8>().0.iter_mut().try_for_each(|part| {
            *part = words.next()?.to_le_bytes();
            Some(())
        })
    };
    fill(&mut state.code)?;
    fill(&mut state.last)?;
    fill(&mut state.name)?;
    let path = |words: &mut dyn Iterator<Item = u64>| -> Option<Vec<u8>> {
        let size = words.next()?;
        // No path is that long.
        let count = usize::try_from(size).ok().filter(|&size| size <= 1 << 16)?.div_ceil(8);
        let mut packed = Vec::with_capacity(1 + count);
        packed.push(size);
        for _ in 0..count {
            packed.push(words.next()?);
        }
        unpack(&packed)
    };
    for _ in 0..words.next()? {
        let rights = words.next()?;
        state.tokens.push(Token { path: path(&mut words)?, is_folder: rights & 1 != 0, rights: Rights::from_bits(u32::try_from(rights >> 1).ok()?)? });
    }
    for _ in 0..words.next()? {
        state.refused.push(path(&mut words)?);
    }
    for _ in 0..words.next()? {
        state.made.insert(words.next()?);
    }
    words.next().is_none().then_some(state)
}

const _: () = assert!(NAME.is_multiple_of(8));

#[cfg(test)]
mod tests {
    use super::super::{CHANGE, MAKE, READ};
    use super::*;

    fn parts(state: &State) -> (Vec<Token>, Vec<u64>, Vec<Vec<u8>>, bool, bool, [u8; 32], [u8; 32], [u8; NAME]) {
        (state.tokens.clone(), state.made.iter().copied().collect(), state.refused.clone(), state.is_sealed, state.is_silent, state.code, state.last, state.name)
    }

    #[test]
    fn a_program_has_the_same_files_after_the_kernel_has_changed() {
        let first = Arc::new(Files::new(None));
        assert!(first.give(b"/home/u/d", true, CHANGE) && first.give(b"/home/u/f", false, READ) && first.give(b"/", true, MAKE));
        {
            let mut state = first.state.lock();
            state.made.extend([7, u64::MAX, 0]);
            state.refused.push(b"/etc/shadow".to_vec());
            (state.code, state.last, state.name) = ([3; 32], [4; 32], *b"a program\0\0\0\0\0\0\0");
        }
        // One that it has started has all of it, and what a person has given to it alone.
        let second = Files::next(first.clone());
        second.state.lock().tokens.push(Token { path: b"/home/u/other".to_vec(), is_folder: false, rights: READ.union(CHANGE) });
        (second.state.lock().is_sealed, second.state.lock().is_silent) = (true, true);
        let again = read(&write(&second)).unwrap();
        assert_eq!(again.tokens.len(), 4);
        assert_eq!((again.is_sealed, again.is_silent, again.code, again.refused.len()), (true, true, [3; 32], 1));
        let files = Files::new(None);
        *files.state.lock() = again;
        for (path, rights) in [(&b"/home/u/d/x"[..], CHANGE), (b"/home/u/f", READ), (b"/home/u/f", CHANGE), (b"/home/u/other", CHANGE), (b"/home/u/z", READ), (b"/x", MAKE)] {
            assert_eq!(files.missing(path, None, rights), second.missing(path, None, rights), "{path:?}");
        }
        assert_eq!(files.state.lock().made, [0, 7, u64::MAX].into_iter().collect());
        // Written once more, it is the same.
        let words = write(&files);
        assert_eq!(parts(&read(&words).unwrap()), parts(&files.state.lock()));
    }

    #[test]
    fn a_list_that_is_cut_gives_nothing() {
        let files = Files::new(None);
        assert!(files.give(b"/home/u/a file", false, CHANGE));
        files.state.lock().refused.push(b"/no".to_vec());
        let words = write(&files);
        assert!(read(&words).is_some());
        assert!((0..words.len()).all(|size| read(&words[..size]).is_none()));
        let longer: Vec<u64> = words.iter().copied().chain([0]).collect();
        assert!(read(&longer).is_none());
    }
}
