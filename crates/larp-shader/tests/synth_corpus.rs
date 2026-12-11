//! Writes a synthetic console-container corpus for `larp translate`, so the
//! whole translation pipeline (decode, IR, structure, emit) can be timed
//! without the title: `LARP_DUMP_DIR=<dir> cargo test -p larp-shader --test
//! synth_corpus -- --ignored --nocapture`, then `larp translate <dir>`.

#[path = "page_boundaries/page_boundary_input.rs"]
mod page_boundary_input;

use page_boundary_input::boundary_container;

/// `count` synthetic compute programs, each `insts` VALU instructions long.
fn program(insts: usize) -> Vec<u8> {
    let mut code = Vec::with_capacity(insts + 1);
    for i in 0..insts {
        let dst = (i % 32) as u32;
        let src1 = ((i + 1) % 32) as u32;
        let src0 = 256 + ((i + 2) % 32) as u32;
        let w = match i % 3 {
            0 => (0x03 << 25) | (dst << 17) | (src1 << 9) | src0, // v_add_f32
            1 => (0x07 << 25) | (dst << 17) | (src1 << 9) | src0, // v_mul_f32
            _ => (0x3F << 25) | (dst << 17) | (0x06 << 9) | src0, // v_cvt_f32_u32
        };
        code.push(w);
    }
    code.push(0xBF81_0000); // s_endpgm
    boundary_container(&code, 64, 0, [1, 1, 1])
}

/// `units` copies of the boundary fixture's global-load body (the encodings
/// that fixture proves translate): the `dx.op` path instead of plain VALU.
fn memory_program(units: usize) -> Vec<u8> {
    const NULL: u32 = 125;
    let v_mov = |dst: u32, src: u32| 0x7E00_0200 | dst << 17 | src;
    let global = |opcode: u32, addr: u32, data: u32, dst: u32, offset: u32| {
        [
            0xDC00_8000 | opcode << 18 | offset,
            dst << 24 | NULL << 16 | data << 8 | addr,
        ]
    };
    let unit = [
        v_mov(0, 0),
        v_mov(1, 1),
        global(0x0D, 0, 0, 4, 0)[0],
        global(0x0D, 0, 0, 4, 0)[1],
        0xBF8C_0000,
        v_mov(2, 2),
        v_mov(3, 3),
        global(0x1C, 2, 4, 0, 0)[0],
        global(0x1C, 2, 4, 0, 0)[1],
        global(0x1C, 2, 5, 0, 4)[0],
        global(0x1C, 2, 5, 0, 4)[1],
    ];
    let mut code = Vec::with_capacity(unit.len() * units + 1);
    for _ in 0..units {
        code.extend_from_slice(&unit);
    }
    code.push(0xBF81_0000);
    boundary_container(&code, 6, 4 << 1, [1, 1, 1])
}

#[test]
#[ignore = "writes a corpus when LARP_DUMP_DIR is set"]
fn dump_corpus() {
    let Ok(dir) = std::env::var("LARP_DUMP_DIR") else {
        return;
    };
    std::fs::create_dir_all(&dir).expect("create the corpus directory");
    for n in 0..1000usize {
        let insts = 1500 + n * 2;
        let path = std::path::Path::new(&dir).join(format!("synth-{n:03}.bin"));
        std::fs::write(&path, program(insts)).expect("write a container");
    }
    eprintln!("corpus: 1000 containers in {dir}");
    if let Ok(dir) = std::env::var("LARP_DUMP_DIR_MEM") {
        std::fs::create_dir_all(&dir).expect("create the memory corpus directory");
        for n in 0..1000usize {
            let units = 750 + n;
            let path = std::path::Path::new(&dir).join(format!("mem-{n:03}.bin"));
            std::fs::write(&path, memory_program(units)).expect("write a container");
        }
        eprintln!("corpus: 1000 memory containers in {dir}");
    }
}

/// The boundary fixture's own global-load program, for checking the container
/// wiring against a known-good shape.
fn boundary_load(width: u8) -> Vec<u8> {
    const NULL: u32 = 125;
    const STORE_BASE: u32 = 0xC000_0100;
    let v_mov = |dst: u32, src: u32| 0x7E00_0200 | dst << 17 | src;
    let global = |opcode: u32, addr: u32, data: u32, dst: u32, offset: u32| {
        [
            0xDC00_8000 | opcode << 18 | offset,
            dst << 24 | NULL << 16 | data << 8 | addr,
        ]
    };
    let vector_width = match width { 2 => 1, 3 => 3, 4 => 2, _ => unreachable!() };
    let mut code = Vec::new();
    code.extend([v_mov(0, 0), v_mov(1, 1)]);
    code.extend(global(0x0C + vector_width, 0, 0, 4, 0));
    code.extend([0xBF8C_0000, v_mov(2, 2), v_mov(3, 3)]);
    for k in 0..u32::from(width) {
        let _ = STORE_BASE;
        code.extend(global(0x1C, 2, 4 + k, 0, 4 * k));
    }
    code.push(0xBF81_0000);
    boundary_container(&code, 4 + u16::from(width), 4 << 1, [1, 1, 1])
}

#[test]
#[ignore = "writes one known-good container when LARP_DUMP_ONE is set"]
fn dump_one() {
    let Ok(dir) = std::env::var("LARP_DUMP_ONE") else { return };
    std::fs::create_dir_all(&dir).expect("dir");
    std::fs::write(std::path::Path::new(&dir).join("one.bin"), boundary_load(2)).expect("write");
}
