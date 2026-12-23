// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: Copyright the Vortex contributors

//! Generate a dictionary file or run scans requested by measure.py.

use std::io;
use std::io::BufRead;
use std::io::Write;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use futures::FutureExt;
use futures::TryStreamExt;
use futures::future::BoxFuture;
use object_store::aws::AmazonS3Builder;
use vortex_array::IntoArray;
use vortex_array::VortexSessionExecute;
use vortex_array::arrays::PrimitiveArray;
use vortex_array::arrays::StructArray;
use vortex_array::buffer::BufferHandle;
use vortex_array::dtype::DType;
use vortex_array::dtype::Nullability;
use vortex_array::dtype::PType;
use vortex_buffer::Alignment;
use vortex_buffer::Buffer;
use vortex_buffer::ByteBuffer;
use vortex_buffer::ByteBufferMut;
use vortex_edition::EDITION_DECLARATIONS;
use vortex_edition::EditionSession;
use vortex_edition::EditionSessionExt;
use vortex_edition::declarations::core::CORE_2026_08_3;
use vortex_error::VortexResult;
use vortex_expr::get_item;
use vortex_expr::lit;
use vortex_expr::root;
use vortex_file::OpenOptionsSessionExt;
use vortex_file::WriteOptionsSessionExt;
use vortex_functions::expr::in_list;
use vortex_functions::expr::list_contains;
use vortex_io::CoalesceConfig;
use vortex_io::VortexReadAt;
use vortex_io::object_store::ObjectStoreReadAt;
use vortex_io::object_store::object_path_from_literal;
use vortex_io::session::RuntimeSession;
use vortex_io::session::RuntimeSessionExt;
use vortex_layout::segments::CountingSegmentSource;
use vortex_layout::session::LayoutSession;
use vortex_session::VortexSession;

#[derive(Clone)]
struct ObservedRead {
    source: Arc<dyn VortexReadAt>,
    reads: Arc<parking_lot::Mutex<Vec<(u64, usize)>>>,
    delay_ms: u64,
    coalesce: bool,
}

impl VortexReadAt for ObservedRead {
    fn size(&self) -> BoxFuture<'static, VortexResult<u64>> {
        self.source.size()
    }

    fn concurrency(&self) -> usize {
        16
    }

    fn coalesce_config(&self) -> Option<CoalesceConfig> {
        self.coalesce.then_some(CoalesceConfig::object_storage())
    }

    fn read_at(
        &self,
        offset: u64,
        length: usize,
        alignment: Alignment,
    ) -> BoxFuture<'static, VortexResult<BufferHandle>> {
        self.reads.lock().push((offset, length));
        let fut = self.source.read_at(offset, length, alignment);
        let delay = self.delay_ms;
        async move {
            if delay > 0 {
                tokio::time::sleep(Duration::from_millis(delay)).await;
            }
            fut.await
        }
        .boxed()
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> VortexResult<()> {
    let session = VortexSession::empty()
        .with::<EditionSession>()
        .with::<LayoutSession>()
        .with::<RuntimeSession>()
        .with_tokio();
    vortex_file::register_default_encodings(&session);
    vortex_functions::initialize(&session);
    for declaration in EDITION_DECLARATIONS {
        session.register_edition(declaration)?;
    }
    session.enable_edition(CORE_2026_08_3)?;
    let args = std::env::args().collect::<Vec<_>>();
    let blocks: usize = args[1].parse().unwrap();
    let rows = blocks * 524288;
    let path = &args[2];
    let mut state = 1234567u32;
    let mut rnd = || {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        state
    };
    let city = Buffer::<i32>::from_iter((0..rows).map(|_| (rnd() % 256) as i32 * 1_000_003));
    let age = Buffer::<u8>::from_iter((0..rows).map(|_| (rnd() % 91 + 7) as u8));
    let hit = [100_000_300i32, 120_000_360];
    let answer = (0..rows)
        .filter(|&i| hit.contains(&city[i]))
        .collect::<Vec<_>>();
    let backend = args[3].as_str();
    let source: Arc<dyn VortexReadAt> = match backend {
        "s3" => {
            let (bucket, key) = path
                .strip_prefix("s3://")
                .and_then(|s| s.split_once('/'))
                .expect("expected s3://bucket/key");
            let store = AmazonS3Builder::from_env().with_bucket_name(bucket).build()?;
            let reader = ObjectStoreReadAt::new(
                Arc::new(store),
                object_path_from_literal(key),
                session.handle(),
            );
            Arc::new(reader.with_concurrency(16))
        }
        "memory" => Arc::new(ByteBuffer::copy_from(std::fs::read(path)?)),
        "write" => {
            let st = StructArray::from_fields(&[
                ("city", city.clone().into_array()),
                ("age", age.clone().into_array()),
            ])?;
            let mut w = ByteBufferMut::empty();
            session
                .write_options()
                .write(&mut w, st.into_array().to_array_stream())
                .await?;
            let buf = w.freeze();
            std::fs::write(path, buf.as_ref())?;
            Arc::new(buf)
        }
        _ => panic!("expected s3, memory or write"),
    };
    let size = source.size().await?;
    let base = session.open_options().open_read(Arc::clone(&source)).await?;
    let footer = base.footer();
    let locs = footer.segment_map();
    let mut code_ids = Vec::new();
    let mut dict_ids = Vec::new();
    for l in footer.layout().depth_first_traversal() {
        let l = l?;
        eprintln!(
            "layout {} {} rows={} seg={:?}",
            l.encoding_id(),
            l.dtype(),
            l.row_count(),
            l.segment_ids()
        );
        if l.encoding_id().as_ref() == "vortex.dict"
            && l.dtype() == &DType::Primitive(PType::I32, Nullability::NonNullable)
        {
            for c in l.slot(1)?.unwrap().depth_first_traversal() {
                for id in c?.segment_ids() {
                    code_ids.push(*id as usize);
                }
            }
            for c in l.slot(0)?.unwrap().depth_first_traversal() {
                for id in c?.segment_ids() {
                    dict_ids.push(*id as usize);
                }
            }
        }
    }
    let code_bytes = code_ids
        .iter()
        .map(|&i| locs[i].length as usize)
        .sum::<usize>();
    let dict_bytes = dict_ids
        .iter()
        .map(|&i| locs[i].length as usize)
        .sum::<usize>();
    eprintln!(
        "file_len={} code_ids={code_ids:?} code_bytes={code_bytes} dict_ids={dict_ids:?} dict_bytes={dict_bytes} hit_rows={}",
        size,
        answer.len()
    );
    for (i, l) in locs.iter().enumerate() {
        eprintln!("segment {i} offset={} bytes={}", l.offset, l.length);
    }
    assert_eq!(code_ids.len(), blocks);
    assert_eq!(dict_ids.len(), 1);
    println!(
        "ready {blocks} {rows} {} {dict_bytes} {code_bytes} {}",
        size,
        answer.len()
    );
    io::stdout().flush().unwrap();

    // The driver sends one command per scan, alternating the two binaries.
    for command in io::stdin().lock().lines() {
        let command = command.unwrap();
        let mut args = command.split_whitespace();
        let pred = args.next().unwrap();
        let col = args.next().unwrap();
        let mode = args.next().unwrap();
        let delay_ms: u64 = args.next().unwrap().parse().unwrap();
        let coalesce = args.next().unwrap() == "on";
        assert!(backend != "s3" || delay_ms == 0);
        let list = pred == "list_contains";
        assert!(list || pred == "in_list" || (pred == "none" && mode == "all"));
        assert!(col == "city" || col == "age");
        let reads = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let io = ObservedRead {
            source: Arc::clone(&source),
            reads: Arc::clone(&reads),
            delay_ms,
            coalesce,
        };

        let file = session
            .open_options()
            .with_footer(footer.clone())
            .open_read(io)
            .await?;
        let segments = CountingSegmentSource::new(file.segment_source());
        let file = file.with_segment_source(Arc::new(segments.clone()));
        let mut scan = file
            .scan()?
            .with_projection(get_item(col, root()).bind(file.dtype())?);
        if mode != "all" {
            let lits = lit(if mode == "miss" {
                vec![100_000_301i32, 120_000_361]
            } else {
                hit.to_vec()
            });
            let field = get_item("city", root());
            let pred = if list {
                list_contains(lits, field)
            } else {
                in_list(field, lits)
            };
            scan = scan.with_filter(pred.bind(file.dtype())?);
        }
        let start = Instant::now();
        let batches = scan.into_stream()?.try_collect::<Vec<_>>().await?;
        let us = start.elapsed().as_micros();
        let count = batches.iter().map(|b| b.len()).sum::<usize>();
        let expected = match mode {
            "miss" => 0,
            "hit" => answer.len(),
            _ => rows,
        };
        assert_eq!(count, expected, "{mode} {col}");
        if mode == "hit" {
            let mut ctx = session.create_execution_ctx();
            let mut j = 0usize;
            for b in &batches {
                let arr = b.clone().execute::<PrimitiveArray>(&mut ctx)?;

                if col == "city" {
                    for &value in arr.into_buffer::<i32>().as_ref() {
                        assert_eq!(value, city[answer[j]]);
                        j += 1;
                    }
                } else {
                    for &value in arr.into_buffer::<u8>().as_ref() {
                        assert_eq!(value, age[answer[j]]);
                        j += 1;
                    }
                }
            }
            assert_eq!(j, count);
        }
        let physical = reads.lock().clone();
        let bytes: usize = physical.iter().map(|x| x.1).sum();
        let touches = |i: usize| {
            physical.iter().any(|&(o, n)| {
                o < locs[i].offset + locs[i].length as u64 && o + n as u64 > locs[i].offset
            })
        };
        let cblocks = code_ids.iter().filter(|i| touches(**i)).count();
        let ablocks = dict_ids.iter().filter(|i| touches(**i)).count();
        let polled = segments.polled_segments();
        let polls = polled
            .iter()
            .filter(|id| code_ids.contains(&(***id as usize)))
            .count();
        let ranges = physical
            .iter()
            .map(|(offset, size)| format!("{offset}+{size}"))
            .collect::<Vec<_>>()
            .join(",");
        println!(
            "scan {us} {bytes} {} {cblocks} {ablocks} {polls} {count} {} {ranges}",
            physical.len(),
            batches.len()
        );
        io::stdout().flush().unwrap();
        tokio::task::yield_now().await;
    }
    Ok(())
}
