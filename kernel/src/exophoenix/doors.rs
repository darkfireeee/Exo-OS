//! What a program had when a fault of the kernel has come at one of its doors: while the registers were being stored, or given back.
//!
//! For some instructions, they are partly in the processor and partly on the stack, and nothing says yet where to go back. But the
//! exception of the fault has saved those of the processor, the stack has not moved, and the entries note which door they are at
//! (`gs:[0x70]`). Together, this is all that the program had: an interrupt ends, a system call begins again, or gives its result.

use crate::arch::x86_64::exceptions::landing::Landing;
use crate::arch::x86_64::exceptions::ExceptionFrame;
use crate::arch::x86_64::gdt::{GDT_USER_CS64, GDT_USER_DS};
use crate::arch::x86_64::smp::percpu::{self, door};
use crate::arch::x86_64::syscall::SyscallFrame;
use crate::scheduler::core::task::ThreadControlBlock;

/// What an interrupt puts at the top of the stack of a thread: a [`Landing`]. A system call needs less.
const WORDS: usize = size_of::<Landing>() / 8;
type Top = [u64; WORDS];

const _: () = assert!(size_of::<SyscallFrame>() < size_of::<Landing>());

/// In [`Top`]: the registers, then what the processor has pushed itself.
const REGISTERS: usize = 5;
const RAX: usize = REGISTERS + 14;
const ERROR: usize = RAX + 1;
const RIP: usize = ERROR + 1;

enum Had {
    /// This call has not begun.
    Call(SyscallFrame),
    /// This one is over, and all of it is still on the stack.
    Result,
    /// The program was interrupted here.
    Program(ExceptionFrame),
}

/// What this processor had at the time.
struct Seen<'a> {
    /// The last door: one of `percpu::door`.
    door: u64,
    fault: &'a ExceptionFrame,
    /// The top of the stack of the thread, with the registers of its call, and what an interrupt has put there: whatever was stored
    /// below the place of the fault is not any more.
    stack: u64,
    call: &'a SyscallFrame,
    top: &'a Top,
    /// `rax` and the stack of the program, that the doors keep aside.
    kept_rax: u64,
    kept_rsp: u64,
    program_cr3: u64,
}

fn is_of_a_program(address: u64) -> bool {
    address >> 47 == 0
}

/// Where an interrupt starts to use the stack: the processor aligns it first.
fn for_an_interrupt(stack: u64) -> u64 {
    stack & !15
}

impl Seen<'_> {
    /// Words between the place of the fault and `top`.
    fn depth(&self, top: u64) -> Option<usize> {
        let bytes = top.checked_sub(self.fault.rsp)?;
        (bytes.is_multiple_of(8) && bytes / 8 <= WORDS as u64 + 1).then_some((bytes / 8) as usize)
    }

    fn had(&self) -> Option<Had> {
        const CALL: usize = size_of::<SyscallFrame>() / 8;
        /// `syscall_exit_asm` pushes that for `iretq`, after a signal.
        const RETURN: usize = 5;
        let fault = self.fault;
        if is_of_a_program(fault.rsp) {
            // On the stack of the program: before `syscall` has changed it, or once it is back.
            return Some(match self.door {
                door::CALL_ENTERS => Had::Call(self.new_call(self.kept_rax, fault.rsp)),
                door::CALL_LEAVES if self.is_back() => Had::Result,
                _ => Had::Call(self.new_call(fault.rax, fault.rsp)),
            });
        }
        let depth = self.depth(self.stack)?;
        match self.door {
            door::CALL_ENTERS if depth < CALL || depth == CALL && !self.call.is_whole() => return Some(Had::Call(self.new_call(self.kept_rax, self.kept_rsp))),
            door::CALL_LEAVES if (CALL..=CALL + RETURN).contains(&depth) && self.call.is_over() => return Some(Had::Result),
            _ => {}
        }
        let depth = self.depth(for_an_interrupt(self.stack))?;
        match self.door {
            // In the kernel for a call, and far from the doors.
            _ if self.call.is_whole() || depth < WORDS - RIP => None,
            door::INTERRUPT_ENTERS => self.program(|_, now| now, self.kept_rax),
            door::CALL_LEAVES if depth <= WORDS - RAX => self.program(|_, now| now, fault.rax),
            door::INTERRUPT_LEAVES => self.leaves(depth),
            _ => None,
        }
    }

    /// The registers go back to the program, or another interrupt has come since, and has not said so yet.
    fn leaves(&self, depth: usize) -> Option<Had> {
        let first = WORDS - depth.min(WORDS);
        // Where the entry of an interrupt goes on, and not what a program had in `rax`.
        let is_a_new_one = first == RAX && is_a_door(self.top[RAX]);
        let rax = match self.fault.rax {
            _ if first <= RAX && !is_a_new_one => self.top[RAX],
            // The last thing that is done with it: the tables of the program.
            rax if rax == self.program_cr3 && rax != 0 => self.kept_rax,
            rax => rax,
        };
        self.program(|at, now| if at >= first && !is_a_new_one { self.top[at] } else { now }, rax)
    }

    /// All registers are those of the program, but the scratch one: `syscall` has just given them back.
    fn is_back(&self) -> bool {
        let (now, call) = (self.fault, self.call);
        call.is_whole()
            && [now.rax, now.r9, now.r8, now.r10, now.rdx, now.rdi, now.rsi, now.rsp, now.r15, now.r14, now.r13, now.r12, now.rbx, now.rbp, now.r11, now.rcx]
                == [call.rax, call.r9, call.r8, call.r10, call.rdx, call.rdi, call.rsi, call.rsp, call.r15, call.r14, call.r13, call.r12, call.rbx, call.rbp, call.r11, call.rcx]
    }

    fn new_call(&self, rax: u64, rsp: u64) -> SyscallFrame {
        let &ExceptionFrame { r15, r14, r13, r12, r11, r10, r9, r8, rbp, rdi, rsi, rdx, rcx, rbx, .. } = self.fault;
        SyscallFrame::not_begun([rax, r9, r8, r10, rdx, rdi, rsi, rsp, r15, r14, r13, r12, rbx, rbp, r11, rcx])
    }

    /// `choose` gets the place of a register in [`Top`], and what the processor has in it.
    fn program(&self, choose: impl Fn(usize, u64) -> u64, rax: u64) -> Option<Had> {
        /// Those that a program may change.
        const FLAGS: u64 = 0x0024_0DD5;
        let now = self.fault;
        let mut own = *now;
        let registers = [
            &mut own.r15, &mut own.r14, &mut own.r13, &mut own.r12, &mut own.r11, &mut own.r10, &mut own.r9, &mut own.r8, &mut own.rbp, &mut own.rdi,
            &mut own.rsi, &mut own.rdx, &mut own.rcx, &mut own.rbx,
        ];
        registers.into_iter().enumerate().for_each(|(i, register)| *register = choose(REGISTERS + i, *register));
        let [rip, _, flags, rsp, _] = *self.top[RIP..].first_chunk()?;
        // The other two are the same for all programs, whatever is there now.
        (own.rax, own.error_code) = (rax, 0);
        (own.rip, own.cs, own.rflags, own.rsp, own.ss) = (rip, GDT_USER_CS64.into(), flags & FLAGS | 0x202, rsp, GDT_USER_DS.into());
        (is_of_a_program(rip) && is_of_a_program(rsp)).then_some(Had::Program(own))
    }
}

/// Whether this is an address in the code of the doors.
fn is_a_door(address: u64) -> bool {
    #[cfg(not(test))]
    {
        extern "C" {
            static __entry_text_start: u8;
            static __entry_text_end: u8;
        }
        (&raw const __entry_text_start as u64..&raw const __entry_text_end as u64).contains(&address)
    }
    // For the tests, there.
    #[cfg(test)]
    (0xFFFF_FFFF_8000_0000..0xFFFF_FFFF_8000_1000).contains(&address)
}

/// Puts back at the top of the stack of `thread` what its program had, if this fault has come at a door. `Some` with where to go back
/// if it was interrupted; for a call, its registers are where they always are.
///
/// # Safety
/// `thread` is the current one, and has a program. Interrupts are off, and nothing of it will run again above the place of the
/// fault. Nobody looks at `fault` after this: it may be where this writes.
pub(super) unsafe fn put_back(fault: &ExceptionFrame, thread: &ThreadControlBlock) -> Option<Option<&'static mut Landing>> {
    let stack = thread.kstack_top();
    let at = (for_an_interrupt(stack) - size_of::<Landing>() as u64) as *mut Top;
    let call = (stack - size_of::<SyscallFrame>() as u64) as *mut SyscallFrame;
    // SAFETY: the top of the stack of the thread, that is mapped.
    let (top, before) = unsafe { (at.read_volatile(), call.read_volatile()) };
    let [door, kept_rax, kept_rsp, program_cr3] = percpu::at_the_doors();
    match (Seen { door, fault, stack, call: &before, top: &top, kept_rax, kept_rsp, program_cr3 }).had()? {
        // SAFETY: as above. What the fault has put there is known already.
        Had::Call(own) => unsafe { call.write(own) },
        Had::Result => {}
        Had::Program(frame) => {
            let landing = at.cast::<Landing>();
            // SAFETY: as above.
            unsafe {
                landing.write(Landing { former: 0, held_end: thread.held_list, preempt_depth: 0, irq_depth: 0, was_inside: 0, frame });
                return Some(landing.as_mut());
            }
        }
    }
    Some(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The top of a stack may be there, or 8 bytes below.
    const STACK: u64 = 0xFFFF_C000_0010_0000;
    const DEEP: usize = 64;
    const KERNEL_CR3: u64 = 0x1000;
    const PROGRAM_CR3: u64 = 0x2800;

    /// A processor, as far as the doors use it.
    #[derive(Clone)]
    struct Machine {
        now: ExceptionFrame,
        stack: [u64; DEEP],
        kept_rax: u64,
        kept_rsp: u64,
        door: u64,
        top: u64,
    }

    fn frame_of(mut word: impl FnMut() -> u64) -> ExceptionFrame {
        ExceptionFrame {
            r15: word(), r14: word(), r13: word(), r12: word(), r11: word(), r10: word(), r9: word(), r8: word(), rbp: word(), rdi: word(), rsi: word(),
            rdx: word(), rcx: word(), rbx: word(), rax: word(), error_code: 0, rip: 0, cs: 8, rflags: 2, rsp: 0, ss: 0,
        }
    }

    fn registers(of: &ExceptionFrame) -> [u64; 15] {
        [of.r15, of.r14, of.r13, of.r12, of.r11, of.r10, of.r9, of.r8, of.rbp, of.rdi, of.rsi, of.rdx, of.rcx, of.rbx, of.rax]
    }

    impl Machine {
        fn push(&mut self, word: u64) {
            self.now.rsp -= 8;
            *self.at(0) = word;
        }

        fn pop(&mut self) -> u64 {
            self.now.rsp += 8;
            *self.at(-1)
        }

        /// The word number `i` from the top of what is on the stack.
        fn at(&mut self, i: i64) -> &mut u64 {
            let index = DEEP as i64 - ((STACK - self.now.rsp) / 8) as i64 + i;
            &mut self.stack[index as usize]
        }

        /// A fault, here: what it stores itself takes the place of whatever is below.
        fn had(&self) -> Option<Had> {
            let mut after = self.clone();
            if after.now.rsp >> 63 != 0 {
                let used = ((STACK - after.now.rsp) / 8) as usize;
                after.stack[..DEEP - used].fill(0xDEAD_DEAD_DEAD_DEAD);
            }
            let end = |top: u64| DEEP - ((STACK - top) / 8) as usize;
            let top = after.stack[..end(for_an_interrupt(self.top))].last_chunk().unwrap();
            let words = &after.stack[end(self.top) - size_of::<SyscallFrame>() / 8..];
            // SAFETY: a record of words, all inside.
            let call = unsafe { &*words.as_ptr().cast() };
            Seen { door: self.door, fault: &self.now, stack: self.top, call, top, kept_rax: self.kept_rax, kept_rsp: self.kept_rsp, program_cr3: PROGRAM_CR3 }.had()
        }

        fn is_a_call_of(&self, program: &ExceptionFrame, what: &str) {
            let Some(Had::Call(call)) = self.had() else { panic!("{what}: no call") };
            let found = [call.r15, call.r14, call.r13, call.r12, call.r11, call.r10, call.r9, call.r8, call.rbp, call.rdi, call.rsi, call.rdx, call.rcx, call.rbx, call.rax];
            assert_eq!((found, call.rsp), (registers(program), program.rsp), "{what}");
            assert!(call.is_whole() && !call.is_over());
        }

        fn was_interrupted_as(&self, program: &ExceptionFrame, what: &str) {
            let Some(Had::Program(found)) = self.had() else { panic!("{what}: no program") };
            assert_eq!((registers(&found), found.rip, found.rsp, found.rflags), (registers(program), program.rip, program.rsp, program.rflags), "{what}");
            assert!(found.from_userspace());
        }
    }

    /// Programs with the registers `words`, and what the last visit to the kernel has left on the stack: a call, or an interrupt.
    fn machines() -> Vec<(ExceptionFrame, Machine)> {
        let mut machines = Vec::new();
        let doors = [door::CALL_LEAVES, door::INTERRUPT_LEAVES, door::CALL_LEAVES, 0];
        for (round, (door, top)) in doors.into_iter().flat_map(|door| [(door, STACK), (door, STACK - 8)]).enumerate() {
            let mut next = round as u64 * 1000;
            let mut program = frame_of(|| {
                next += 1;
                next * 0x0101_0101_0101
            });
            (program.rip, program.rsp, program.rflags) = (0x40_1234, 0x7FFF_0000_1238, 0x246);
            if round == 5 {
                // Nothing but zeros, as at the start.
                program = ExceptionFrame { rip: program.rip, rsp: program.rsp, rflags: program.rflags, cs: 8, ss: 0, ..frame_of(|| 0) };
            }
            let mut stack = [0x5A5A_5A5A; DEEP];
            if door == door::CALL_LEAVES {
                // `kept_rcx`, `kept_r11`, `keeps_all`: a call that is over.
                let end = DEEP - ((STACK - top) / 8) as usize;
                stack[end - 3..end].copy_from_slice(&[0, 77, 2]);
            }
            machines.push((program, Machine { now: program, stack, kept_rax: 0xBAD, kept_rsp: 0xBAD, door, top }));
        }
        machines
    }

    use alloc::vec::Vec;

    #[test]
    fn a_call_that_enters_begins_again() {
        for (mut program, mut machine) in machines() {
            // What `syscall` does.
            (program.rcx, program.r11) = (program.rip, program.rflags);
            machine.now = ExceptionFrame { rcx: program.rcx, r11: program.r11, ..program };
            let program = machine.now;
            machine.is_a_call_of(&program, "it has just come in");
            machine.kept_rax = program.rax;
            machine.is_a_call_of(&program, "rax is kept");
            machine.door = door::CALL_ENTERS;
            machine.is_a_call_of(&program, "it says where it is");
            machine.now.rax = KERNEL_CR3;
            machine.is_a_call_of(&program, "rax is used");
            machine.now.rax = program.rax;
            machine.kept_rsp = program.rsp;
            machine.is_a_call_of(&program, "its stack is kept");
            machine.now.rsp = machine.top;
            machine.is_a_call_of(&program, "on the stack of the thread");
            let now = program;
            let words = [
                0, u64::MAX, 0, now.rcx, now.r11, now.rbp, now.rbx, now.r12, now.r13, now.r14, now.r15, now.rsp, now.rsi, now.rdi, now.rdx, now.r10, now.r8, now.r9,
                now.rax,
            ];
            for (i, word) in words.into_iter().enumerate() {
                machine.push(word);
                machine.is_a_call_of(&program, &std::format!("after {} words", i + 1));
            }
            *machine.at(18) = 1;
            assert!(machine.had().is_none(), "its registers are where they always are");
        }
    }

    #[test]
    fn a_call_that_leaves_gives_its_result() {
        for (program, mut machine) in machines() {
            let mut garbage = 0xFFFF_8000_0000_0000;
            let call = SyscallFrame::not_begun([
                program.rax, program.r9, program.r8, program.r10, program.rdx, program.rdi, program.rsi, program.rsp, program.r15, program.r14, program.r13,
                program.r12, program.rbx, program.rbp, program.rflags, program.rip,
            ]);
            machine.now = frame_of(|| {
                garbage += 8;
                garbage
            });
            machine.now.rsp = machine.top;
            [2, 33, 0, call.rcx, call.r11, call.rbp, call.rbx, call.r12, call.r13, call.r14, call.r15, call.rsp, call.rsi, call.rdi, call.rdx, call.r10, call.r8, call.r9, call.rax]
                .into_iter()
                .for_each(|word| machine.push(word));
            machine.door = door::CALL_LEAVES;
            let is_over = |machine: &Machine, what: &str| assert!(matches!(machine.had(), Some(Had::Result)), "{what}");
            is_over(&machine, "it says where it is");
            // What `iretq` needs, after a signal.
            let mut other = machine.clone();
            for _ in 0..5 {
                other.push(3);
                is_over(&other, "for iretq");
            }
            let now = &mut machine.now;
            (now.rax, now.r9, now.r8, now.r10, now.rdx, now.rdi, now.rsi) = (call.rax, call.r9, call.r8, call.r10, call.rdx, call.rdi, call.rsi);
            (now.r15, now.r14, now.r13, now.r12, now.rbx, now.rbp, now.r11, now.rcx) = (call.r15, call.r14, call.r13, call.r12, call.rbx, call.rbp, call.r11, call.rcx);
            is_over(&machine, "all are back");
            machine.kept_rax = call.rax;
            machine.now.rax = PROGRAM_CR3;
            is_over(&machine, "rax is used");
            machine.now.rax = call.rax;
            machine.now.rsp = call.rsp;
            is_over(&machine, "on its own stack");
            // The program goes on, and another call comes in, that has not said so yet.
            machine.now.rax = call.rax + 1;
            assert!(matches!(machine.had(), Some(Had::Call(new)) if new.rax == call.rax + 1));
        }
    }

    /// What the processor does for an interrupt of a program.
    fn interrupt(machine: &mut Machine, program: &ExceptionFrame) {
        machine.now.rsp = machine.top & !15;
        [0x33, program.rsp, program.rflags, 0x3B, program.rip].into_iter().for_each(|word| machine.push(word));
    }

    #[test]
    fn a_program_that_is_being_interrupted_goes_on() {
        for (program, mut machine) in machines().into_iter().filter(|(_, machine)| machine.door != 0) {
            interrupt(&mut machine, &program);
            machine.was_interrupted_as(&program, "it has just come in");
            machine.push(0);
            machine.was_interrupted_as(&program, "no error code");
            machine.push(0xFFFF_FFFF_8000_0123);
            machine.was_interrupted_as(&program, "in the door");
            machine.kept_rax = program.rax;
            machine.was_interrupted_as(&program, "rax is kept");
            machine.door = door::INTERRUPT_ENTERS;
            machine.was_interrupted_as(&program, "it says where it is");
            machine.now.rax = KERNEL_CR3;
            machine.was_interrupted_as(&program, "rax is used");
            machine.now.rax = program.rax;
            machine.pop();
            machine.was_interrupted_as(&program, "out of the door");
            let own = registers(&program);
            for (i, word) in own.into_iter().rev().chain([0, 1, 0, 0xFFFF_C000_0000_0000, 0]).enumerate() {
                machine.push(word);
                machine.was_interrupted_as(&program, &std::format!("after {} words", i + 1));
            }
        }
    }

    #[test]
    fn a_program_that_gets_its_registers_back_goes_on() {
        for (program, mut machine) in machines() {
            interrupt(&mut machine, &program);
            machine.push(0);
            registers(&program).into_iter().rev().chain([0, 1, 0, 0xFFFF_C000_0000_0000, 0]).for_each(|word| machine.push(word));
            let mut garbage = 0xFFFF_8000_0000_0000;
            machine.now = ExceptionFrame { rsp: machine.now.rsp, ..frame_of(|| {
                garbage += 8;
                garbage
            }) };
            (machine.door, machine.kept_rax) = (door::INTERRUPT_LEAVES, 0xBAD);
            machine.was_interrupted_as(&program, "it says where it is");
            for _ in 0..REGISTERS {
                machine.pop();
                machine.was_interrupted_as(&program, "before the registers");
            }
            for i in 0..15 {
                let word = machine.pop();
                let now = &mut machine.now;
                *[
                    &mut now.r15, &mut now.r14, &mut now.r13, &mut now.r12, &mut now.r11, &mut now.r10, &mut now.r9, &mut now.r8, &mut now.rbp, &mut now.rdi,
                    &mut now.rsi, &mut now.rdx, &mut now.rcx, &mut now.rbx, &mut now.rax,
                ][i] = word;
                machine.was_interrupted_as(&program, &std::format!("{} registers are back", i + 1));
            }
            machine.pop();
            machine.was_interrupted_as(&program, "without the error code");
            machine.kept_rax = program.rax;
            machine.was_interrupted_as(&program, "rax is kept");
            machine.now.rax = PROGRAM_CR3;
            machine.was_interrupted_as(&program, "rax is used");
            machine.now.rax = program.rax;
            // The last instruction finds something wrong in what it needs.
            *machine.at(1) ^= 1 << 5;
            *machine.at(4) ^= 1 << 13;
            machine.was_interrupted_as(&program, "what is always the same was damaged");
            *machine.at(0) = 1 << 60;
            assert!(machine.had().is_none(), "nothing says where it was");
        }
    }

    /// A processor has taken another door since this thread has come in: it is somewhere in its call.
    #[test]
    fn a_thread_that_is_far_from_the_doors_is_left_alone() {
        for (program, machine) in machines() {
            for door in 0..=4 {
                for depth in 25..DEEP as u64 - 1 {
                    let mut machine = Machine { now: ExceptionFrame { rsp: machine.top - 8 * depth, ..program }, door, ..machine.clone() };
                    let end = DEEP - ((STACK - machine.top) / 8) as usize;
                    machine.stack[end - 3..end].copy_from_slice(&[0, 77, 1]);
                    assert!(machine.had().is_none(), "door {door}, {depth} words");
                }
            }
        }
    }
}
