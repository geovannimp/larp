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
}
