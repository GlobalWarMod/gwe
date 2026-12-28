use gwe_assets_xray::{ogf::OgfFile, select_swi_window, SwiIndexView};
use std::io::{self, BufRead};
fn visit(o: &OgfFile, r: &mut [usize; 6]) -> Option<()> {
    if let (Some(v), Some(i)) = (&o.vertices, &o.indices) {
        let n = i.count as usize;
        let m = v.count as usize;
        let (st, ct, nv) = match o.header.vtype {
            4 => {
                let s = select_swi_window(
                    &o.swi.as_ref()?.sw,
                    &SwiIndexView {
                        indices: &i.raw,
                        index_count: n,
                        vertex_count: m,
                    },
                )
                .ok()?;
                r[3] += 1;
                (
                    s.window.window.offset as usize,
                    s.window.index_count as usize,
                    s.window.vertex_count as usize,
                )
            }
            5 => (0, n, m),
            _ => return None,
        };
        if ct % 3 != 0
            || i.raw
                .get(2 * st..2 * (st + ct))?
                .chunks_exact(2)
                .any(|x| u16::from_le_bytes([x[0], x[1]]) as usize >= nv)
        {
            return None;
        }
        r[0] += ct / 3;
        r[1] += m;
        r[2] += 1;
        r[4] += n / 3;
        r[5] += nv;
    } else if o.vertices.is_some() || o.indices.is_some() || !o.children_links.is_empty() {
        return None;
    }
    for ch in &o.children {
        visit(ch, r)?
    }
    Some(())
}
fn main() {
    for line in io::stdin().lock().lines() {
        let p = line.unwrap();
        let mut r = [0; 6];
        match OgfFile::parse(&std::fs::read(&p).unwrap()) {
            Ok(o) if visit(&o, &mut r).is_some() && r[0] > 0 => {
                println!("{} {} {} {} {} {}", r[0], r[1], r[2], r[3], r[4], r[5])
            }
            Ok(_) => println!("other"),
            Err(e) => {
                eprintln!("{p} {e}");
                println!("err")
            }
        }
    }
}
