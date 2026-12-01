//! Checks the SM70 decoder against NVIDIA's disassembler: reads `nvdisasm -hex` output (an
//! instruction's text and its first 64-bit word on one line, the second word on the next) and
//! prints, once per opcode, every instruction the decoder does not know, with nvdisasm's text:
//!   nvdisasm -hex -c kernel.cubin > k.sass
//!   cargo run -p maxwell-shader --example sm70check -- k.sass...
//! Lines `SASS_BEGIN NAME` name the program the instructions after them come from.
use maxwell_shader::decode_sm70::decode;
use maxwell_shader::isa::Op;
use std::collections::BTreeMap;

fn word(line: &str) -> Option<u64> {
    let at = line.rfind("/* 0x")?;
    let hex = line[at + 5..].split_whitespace().next()?;
    u64::from_str_radix(hex, 16).ok()
}

fn main() {
    // opcode -> (count, first example: program, nvdisasm text, raw)
    let mut unknown: BTreeMap<u32, (u32, String, String, u128)> = BTreeMap::new();
    let (mut total, mut bad) = (0u32, 0u32);
    for path in std::env::args().skip(1) {
        let text = std::fs::read(&path).expect("read the listing");
        let text = String::from_utf8_lossy(&text);
        let mut program = path.clone();
        let mut lines = text.lines().peekable();
        while let Some(line) = lines.next() {
            if let Some(name) = line.trim().strip_prefix("SASS_BEGIN ") {
                program = name.to_string();
                continue;
            }
            let Some(lo) = word(line) else { continue };
            let Some(start) = line.find("*/") else { continue };
            if !line.trim_start().starts_with("/*") {
                continue;
            }
            let Some(hi) = lines.peek().and_then(|l| word(l)) else { continue };
            lines.next();
            let addr = line.trim_start()[2..].split("*/").next().and_then(|a| u32::from_str_radix(a.trim(), 16).ok()).unwrap_or(0);
            let raw = (hi as u128) << 64 | lo as u128;
            let asm = line[start + 2..line.rfind("/*").unwrap()].trim().trim_end_matches(';').trim().to_string();
            total += 1;
            if decode(addr, raw).iter().any(|i| matches!(i.op, Op::Invalid(_))) {
                bad += 1;
                let e = unknown.entry((raw & 0xfff) as u32).or_insert((0, program.clone(), asm, raw));
                e.0 += 1;
            }
        }
    }
    for (op, (n, program, asm, raw)) in &unknown {
        println!("{op:03x} x{n:<5} {raw:032x}  {asm}   ({program})");
    }
    println!("{bad} of {total} instructions not decoded, {} opcodes", unknown.len());
}
