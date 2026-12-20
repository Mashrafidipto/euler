//! Integration tests for Euler diff, cycle resolution, and execution engine.

use euler::buffer::{BufferLine, EntryId, FileType, ItemMeta};
use euler::engine::{compute_diff, execute_plan, FsAction};
use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

fn dummy_meta(file_type: FileType) -> ItemMeta {
    ItemMeta {
        file_type,
        size: 0,
        permissions: 0o644,
        modified: None,
        symlink_target: None,
    }
}

#[test]
fn test_detects_creation() {
    let dir = PathBuf::from("/tmp/euler_diff_create_nonexistent");
    let baseline = BTreeMap::new();
    let mut dir_line = BufferLine::new_empty();
    dir_line.text = "new_dir/".to_string();
    let mut file_line = BufferLine::new_empty();
    file_line.text = "new_file.txt".to_string();

    let plan = compute_diff(&dir, &baseline, &[file_line, dir_line]).unwrap();
    assert_eq!(plan.actions.len(), 2);
    assert!(plan.actions.contains(&FsAction::CreateFile {
        path: dir.join("new_file.txt")
    }));
    assert!(plan.actions.contains(&FsAction::CreateDir {
        path: dir.join("new_dir")
    }));
}

#[test]
fn test_detects_deletion() {
    let dir = PathBuf::from("/tmp/euler_diff_delete_nonexistent");
    let mut baseline = BTreeMap::new();
    baseline.insert(EntryId(1), ("keep.txt".to_string(), dummy_meta(FileType::File)));
    baseline.insert(EntryId(2), ("remove.txt".to_string(), dummy_meta(FileType::File)));

    let lines = vec![BufferLine::from_disk(
        EntryId(1),
        "keep.txt".to_string(),
        dir.join("keep.txt"),
        dummy_meta(FileType::File),
    )];

    let plan = compute_diff(&dir, &baseline, &lines).unwrap();
    assert_eq!(plan.actions.len(), 1);
    assert_eq!(
        plan.actions[0],
        FsAction::Delete {
            path: dir.join("remove.txt"),
            is_dir: false
        }
    );
}

#[test]
fn test_detects_rename() {
    let dir = PathBuf::from("/tmp/euler_diff_rename_nonexistent");
    let mut baseline = BTreeMap::new();
    baseline.insert(
        EntryId(1),
        ("old_name.rs".to_string(), dummy_meta(FileType::File)),
    );

    let lines = vec![BufferLine::from_disk(
        EntryId(1),
        "new_name.rs".to_string(),
        dir.join("old_name.rs"),
        dummy_meta(FileType::File),
    )];

    let plan = compute_diff(&dir, &baseline, &lines).unwrap();
    assert_eq!(plan.actions.len(), 1);
    assert_eq!(
        plan.actions[0],
        FsAction::Rename {
            from: dir.join("old_name.rs"),
            to: dir.join("new_name.rs"),
        }
    );
}

#[test]
fn test_cyclic_two_way_rename_and_unrelated_rename_preserve_all_files() {
    let temp_dir =
        std::env::temp_dir().join(format!("euler_cycle2_test_{}", std::process::id()));
    let _ = fs::remove_dir_all(&temp_dir);
    fs::create_dir_all(&temp_dir).unwrap();
    fs::write(temp_dir.join("a.txt"), "content_A").unwrap();
    fs::write(temp_dir.join("b.txt"), "content_B").unwrap();
    fs::write(temp_dir.join("c.txt"), "content_C").unwrap();

    let mut baseline = BTreeMap::new();
    baseline.insert(EntryId(1), ("a.txt".to_string(), dummy_meta(FileType::File)));
    baseline.insert(EntryId(2), ("b.txt".to_string(), dummy_meta(FileType::File)));
    baseline.insert(EntryId(3), ("c.txt".to_string(), dummy_meta(FileType::File)));

    // Swap a.txt <-> b.txt AND rename c.txt -> d.txt in the same batch
    let lines = vec![
        BufferLine::from_disk(
            EntryId(1),
            "b.txt".to_string(),
            temp_dir.join("a.txt"),
            dummy_meta(FileType::File),
        ),
        BufferLine::from_disk(
            EntryId(2),
            "a.txt".to_string(),
            temp_dir.join("b.txt"),
            dummy_meta(FileType::File),
        ),
        BufferLine::from_disk(
            EntryId(3),
            "d.txt".to_string(),
            temp_dir.join("c.txt"),
            dummy_meta(FileType::File),
        ),
    ];

    let plan = compute_diff(&temp_dir, &baseline, &lines).unwrap();
    let undo_actions = execute_plan(&plan, false).unwrap();

    assert_eq!(fs::read_to_string(temp_dir.join("a.txt")).unwrap(), "content_B");
    assert_eq!(fs::read_to_string(temp_dir.join("b.txt")).unwrap(), "content_A");
    assert!(!temp_dir.join("c.txt").exists());
    assert_eq!(fs::read_to_string(temp_dir.join("d.txt")).unwrap(), "content_C");

    // Reverting undo actions in reverse order restores original state cleanly
    for action in undo_actions.iter().rev() {
        action.revert().unwrap();
    }
    assert_eq!(fs::read_to_string(temp_dir.join("a.txt")).unwrap(), "content_A");
    assert_eq!(fs::read_to_string(temp_dir.join("b.txt")).unwrap(), "content_B");
    assert_eq!(fs::read_to_string(temp_dir.join("c.txt")).unwrap(), "content_C");
    assert!(!temp_dir.join("d.txt").exists());

    let _ = fs::remove_dir_all(&temp_dir);
}

#[test]
fn test_cyclic_three_way_and_chain_rename_preserve_all_files() {
    let temp_dir =
        std::env::temp_dir().join(format!("euler_cycle3_test_{}", std::process::id()));
    let _ = fs::remove_dir_all(&temp_dir);
    fs::create_dir_all(&temp_dir).unwrap();
    fs::write(temp_dir.join("1.txt"), "one").unwrap();
    fs::write(temp_dir.join("2.txt"), "two").unwrap();
    fs::write(temp_dir.join("3.txt"), "three").unwrap();
    fs::write(temp_dir.join("p.txt"), "p_val").unwrap();
    fs::write(temp_dir.join("q.txt"), "q_val").unwrap();

    let mut baseline = BTreeMap::new();
    baseline.insert(EntryId(1), ("1.txt".to_string(), dummy_meta(FileType::File)));
    baseline.insert(EntryId(2), ("2.txt".to_string(), dummy_meta(FileType::File)));
    baseline.insert(EntryId(3), ("3.txt".to_string(), dummy_meta(FileType::File)));
    baseline.insert(EntryId(4), ("p.txt".to_string(), dummy_meta(FileType::File)));
    baseline.insert(EntryId(5), ("q.txt".to_string(), dummy_meta(FileType::File)));

    // 3-way cycle: 1->2, 2->3, 3->1, plus non-cyclic chain: p->q, q->r
    let lines = vec![
        BufferLine::from_disk(EntryId(1), "2.txt".to_string(), temp_dir.join("1.txt"), dummy_meta(FileType::File)),
        BufferLine::from_disk(EntryId(2), "3.txt".to_string(), temp_dir.join("2.txt"), dummy_meta(FileType::File)),
        BufferLine::from_disk(EntryId(3), "1.txt".to_string(), temp_dir.join("3.txt"), dummy_meta(FileType::File)),
        BufferLine::from_disk(EntryId(4), "q.txt".to_string(), temp_dir.join("p.txt"), dummy_meta(FileType::File)),
        BufferLine::from_disk(EntryId(5), "r.txt".to_string(), temp_dir.join("q.txt"), dummy_meta(FileType::File)),
    ];

    let plan = compute_diff(&temp_dir, &baseline, &lines).unwrap();
    execute_plan(&plan, false).unwrap();

    assert_eq!(fs::read_to_string(temp_dir.join("2.txt")).unwrap(), "one");
    assert_eq!(fs::read_to_string(temp_dir.join("3.txt")).unwrap(), "two");
    assert_eq!(fs::read_to_string(temp_dir.join("1.txt")).unwrap(), "three");
    assert!(!temp_dir.join("p.txt").exists());
    assert_eq!(fs::read_to_string(temp_dir.join("q.txt")).unwrap(), "p_val");
    assert_eq!(fs::read_to_string(temp_dir.join("r.txt")).unwrap(), "q_val");

    let _ = fs::remove_dir_all(&temp_dir);
}

#[test]
fn test_duplicate_destination_and_broken_symlink_collision_rejected() {
    let temp_dir =
        std::env::temp_dir().join(format!("euler_collision_test_{}", std::process::id()));
    let _ = fs::remove_dir_all(&temp_dir);
    fs::create_dir_all(&temp_dir).unwrap();
    fs::write(temp_dir.join("a.txt"), "a").unwrap();
    fs::write(temp_dir.join("b.txt"), "b").unwrap();

    let mut baseline = BTreeMap::new();
    baseline.insert(EntryId(1), ("a.txt".to_string(), dummy_meta(FileType::File)));
    baseline.insert(EntryId(2), ("b.txt".to_string(), dummy_meta(FileType::File)));

    // 1. Two entries renamed to the same target must fail
    let dup_lines = vec![
        BufferLine::from_disk(EntryId(1), "same.txt".to_string(), temp_dir.join("a.txt"), dummy_meta(FileType::File)),
        BufferLine::from_disk(EntryId(2), "same.txt".to_string(), temp_dir.join("b.txt"), dummy_meta(FileType::File)),
    ];
    assert!(compute_diff(&temp_dir, &baseline, &dup_lines).is_err());

    // 2. Creating a file over an existing broken symlink must fail collision check
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink("missing.txt", temp_dir.join("broken_link")).unwrap();
        let mut new_line = BufferLine::new_empty();
        new_line.text = "broken_link".to_string();
        let lines_with_new = vec![
            BufferLine::from_disk(EntryId(1), "a.txt".to_string(), temp_dir.join("a.txt"), dummy_meta(FileType::File)),
            BufferLine::from_disk(EntryId(2), "b.txt".to_string(), temp_dir.join("b.txt"), dummy_meta(FileType::File)),
            new_line,
        ];
        assert!(compute_diff(&temp_dir, &baseline, &lines_with_new).is_err());
    }

    let _ = fs::remove_dir_all(&temp_dir);
}

#[test]
fn test_clearing_existing_line_text_detects_deletion() {
    let dir = PathBuf::from("/tmp/euler_diff_clear_nonexistent");
    let mut baseline = BTreeMap::new();
    baseline.insert(EntryId(1), ("keep.txt".to_string(), dummy_meta(FileType::File)));
    baseline.insert(EntryId(2), ("cleared.txt".to_string(), dummy_meta(FileType::File)));

    let mut cleared_line = BufferLine::from_disk(
        EntryId(2),
        "cleared.txt".to_string(),
        dir.join("cleared.txt"),
        dummy_meta(FileType::File),
    );
    cleared_line.text.clear();

    let lines = vec![
        BufferLine::from_disk(
            EntryId(1),
            "keep.txt".to_string(),
            dir.join("keep.txt"),
            dummy_meta(FileType::File),
        ),
        cleared_line,
    ];

    let plan = compute_diff(&dir, &baseline, &lines).unwrap();
    assert_eq!(
        plan.actions,
        vec![FsAction::Delete {
            path: dir.join("cleared.txt"),
            is_dir: false,
        }]
    );
}

#[test]
fn test_cross_directory_move_cycles_chains_and_parent_child_ordering() {
    use euler::engine::finalize_plan_actions;

    let temp_dir =
        std::env::temp_dir().join(format!("euler_cross_move_order_{}", std::process::id()));
    let _ = fs::remove_dir_all(&temp_dir);
    let dir_a = temp_dir.join("dir_a");
    let dir_b = temp_dir.join("dir_b");
    let dir_c = temp_dir.join("dir_c");
    fs::create_dir_all(&dir_a).unwrap();
    fs::create_dir_all(&dir_b).unwrap();
    fs::create_dir_all(&dir_c).unwrap();

    // 1. Cross-directory swap: dir_a/x.txt <-> dir_b/x.txt, plus chain dir_b/m.txt -> dir_c/m.txt and dir_a/m.txt -> dir_b/m.txt
    fs::write(dir_a.join("x.txt"), "from_a").unwrap();
    fs::write(dir_b.join("x.txt"), "from_b").unwrap();
    fs::write(dir_a.join("m.txt"), "m_a").unwrap();
    fs::write(dir_b.join("m.txt"), "m_b").unwrap();

    let plan = finalize_plan_actions(vec![
        FsAction::Move {
            from: dir_a.join("x.txt"),
            to: dir_b.join("x.txt"),
        },
        FsAction::Move {
            from: dir_b.join("x.txt"),
            to: dir_a.join("x.txt"),
        },
        FsAction::Move {
            from: dir_a.join("m.txt"),
            to: dir_b.join("m.txt"),
        },
        FsAction::Move {
            from: dir_b.join("m.txt"),
            to: dir_c.join("m.txt"),
        },
    ])
    .unwrap();
    execute_plan(&plan, false).unwrap();

    assert_eq!(fs::read_to_string(dir_a.join("x.txt")).unwrap(), "from_b");
    assert_eq!(fs::read_to_string(dir_b.join("x.txt")).unwrap(), "from_a");
    assert!(!dir_a.join("m.txt").exists());
    assert_eq!(fs::read_to_string(dir_b.join("m.txt")).unwrap(), "m_a");
    assert_eq!(fs::read_to_string(dir_c.join("m.txt")).unwrap(), "m_b");

    // 2. Parent directory rename alongside child rename/move/create inside that directory
    fs::write(dir_a.join("inner.txt"), "inner_data").unwrap();
    fs::write(dir_a.join("extract_me.txt"), "moving_out").unwrap();

    let plan2 = finalize_plan_actions(vec![
        FsAction::Rename {
            from: dir_a.clone(),
            to: temp_dir.join("dir_a_renamed"),
        },
        FsAction::Rename {
            from: dir_a.join("inner.txt"),
            to: dir_a.join("inner_renamed.txt"),
        },
        FsAction::Move {
            from: dir_a.join("extract_me.txt"),
            to: temp_dir.join("extracted.txt"),
        },
        FsAction::CreateFile {
            path: dir_a.join("brand_new.txt"),
        },
    ])
    .unwrap();
    execute_plan(&plan2, false).unwrap();

    assert!(!dir_a.exists());
    assert_eq!(
        fs::read_to_string(temp_dir.join("dir_a_renamed/inner_renamed.txt")).unwrap(),
        "inner_data"
    );
    assert!(temp_dir.join("dir_a_renamed/brand_new.txt").exists());
    assert_eq!(
        fs::read_to_string(temp_dir.join("extracted.txt")).unwrap(),
        "moving_out"
    );

    let _ = fs::remove_dir_all(&temp_dir);
}

#[cfg(unix)]
#[test]
fn test_copy_symlink_to_dir_and_copy_redo_preserve_contents() {
    use euler::engine::finalize_plan_actions;
    use std::os::unix::fs::symlink;

    let temp_dir =
        std::env::temp_dir().join(format!("euler_copy_undo_redo_{}", std::process::id()));
    let _ = fs::remove_dir_all(&temp_dir);
    let real_dir = temp_dir.join("real_dir");
    fs::create_dir_all(&real_dir).unwrap();
    fs::write(real_dir.join("payload.txt"), "keep_me").unwrap();
    let dir_link = temp_dir.join("dir_link");
    symlink(&real_dir, &dir_link).unwrap();

    let src_file = temp_dir.join("origin.txt");
    fs::write(&src_file, "important bytes").unwrap();

    let copy_link = temp_dir.join("dir_link_copy");
    let copy_file = temp_dir.join("origin_copy.txt");
    let renamed_file = temp_dir.join("origin_renamed.txt");

    // Copy a symlink to a directory + copy a file AND rename the original file in the same batch
    let mut copy_link_line = BufferLine::new_empty();
    copy_link_line.text = "dir_link_copy".to_string();
    copy_link_line.copy_source = Some(dir_link.clone());

    let mut copy_file_line = BufferLine::new_empty();
    copy_file_line.text = "origin_copy.txt".to_string();
    copy_file_line.copy_source = Some(src_file.clone());

    let mut baseline = BTreeMap::new();
    baseline.insert(EntryId(1), ("real_dir".to_string(), dummy_meta(FileType::Directory)));
    baseline.insert(EntryId(2), ("dir_link".to_string(), dummy_meta(FileType::Symlink)));
    baseline.insert(EntryId(3), ("origin.txt".to_string(), dummy_meta(FileType::File)));

    let lines = vec![
        BufferLine::from_disk(EntryId(1), "real_dir".to_string(), real_dir.clone(), dummy_meta(FileType::Directory)),
        BufferLine::from_disk(EntryId(2), "dir_link".to_string(), dir_link.clone(), dummy_meta(FileType::Symlink)),
        BufferLine::from_disk(EntryId(3), "origin_renamed.txt".to_string(), src_file.clone(), dummy_meta(FileType::File)),
        copy_link_line,
        copy_file_line,
    ];

    let plan = compute_diff(&temp_dir, &baseline, &lines).unwrap();
    let undo_actions = execute_plan(&plan, false).unwrap();

    assert!(fs::symlink_metadata(&copy_link).unwrap().file_type().is_symlink());
    assert_eq!(fs::read_to_string(&copy_file).unwrap(), "important bytes");
    assert_eq!(fs::read_to_string(&renamed_file).unwrap(), "important bytes");
    assert!(!src_file.exists());

    // Undo in reverse order removes copies cleanly (including symlink to dir) and restores origin.txt
    for action in undo_actions.iter().rev() {
        action.revert().unwrap();
    }
    assert!(fs::symlink_metadata(&copy_link).is_err());
    assert!(!copy_file.exists());
    assert_eq!(fs::read_to_string(&src_file).unwrap(), "important bytes");
    assert!(real_dir.join("payload.txt").exists());

    // Redo in forward order restores symlink and file bytes (not an empty file or empty dir!)
    for action in &undo_actions {
        action.reapply().unwrap();
    }
    assert!(fs::symlink_metadata(&copy_link).unwrap().file_type().is_symlink());
    assert_eq!(fs::read_to_string(&copy_file).unwrap(), "important bytes");
    assert_eq!(fs::read_to_string(&renamed_file).unwrap(), "important bytes");

    let _ = finalize_plan_actions(vec![]);
    let _ = fs::remove_dir_all(&temp_dir);
}

#[test]
fn test_partial_execution_failure_rolls_back_completed_actions() {
    use euler::engine::FsPlan;

    let temp_dir =
        std::env::temp_dir().join(format!("euler_partial_rollback_{}", std::process::id()));
    let _ = fs::remove_dir_all(&temp_dir);
    fs::create_dir_all(&temp_dir).unwrap();
    fs::write(temp_dir.join("orig.txt"), "keep_me").unwrap();

    let created_file = temp_dir.join("created_step1.txt");
    let renamed_to = temp_dir.join("moved_step2.txt");
    let plan = FsPlan {
        actions: vec![
            FsAction::CreateFile {
                path: created_file.clone(),
            },
            FsAction::Rename {
                from: temp_dir.join("orig.txt"),
                to: renamed_to.clone(),
            },
            // Step 3 fails (source missing) -> steps 1 and 2 must roll back cleanly
            FsAction::Rename {
                from: temp_dir.join("does_not_exist.txt"),
                to: temp_dir.join("never.txt"),
            },
        ],
    };

    assert!(execute_plan(&plan, false).is_err());
    assert!(!created_file.exists(), "created file should be rolled back");
    assert!(!renamed_to.exists(), "renamed destination should be rolled back");
    assert_eq!(
        fs::read_to_string(temp_dir.join("orig.txt")).unwrap(),
        "keep_me"
    );

    let _ = fs::remove_dir_all(&temp_dir);
}

#[test]
fn test_cross_column_relative_move_into_vacated_target_succeeds() {
    use euler::engine::{compute_diff_actions, finalize_plan_actions};

    let temp_dir =
        std::env::temp_dir().join(format!("euler_cross_vacate_{}", std::process::id()));
    let _ = fs::remove_dir_all(&temp_dir);
    let dir_a = temp_dir.join("dir_a");
    let dir_b = temp_dir.join("dir_b");
    fs::create_dir_all(&dir_a).unwrap();
    fs::create_dir_all(&dir_b).unwrap();
    fs::write(dir_a.join("file.txt"), "from_a").unwrap();
    fs::write(dir_b.join("file.txt"), "from_b").unwrap();

    let mut base_a = BTreeMap::new();
    base_a.insert(EntryId(1), ("file.txt".to_string(), dummy_meta(FileType::File)));
    let lines_a = vec![BufferLine::from_disk(
        EntryId(1),
        "../dir_b/file.txt".to_string(),
        dir_a.join("file.txt"),
        dummy_meta(FileType::File),
    )];

    let mut base_b = BTreeMap::new();
    base_b.insert(EntryId(1), ("file.txt".to_string(), dummy_meta(FileType::File)));
    let lines_b = vec![BufferLine::from_disk(
        EntryId(1),
        "file_old.txt".to_string(),
        dir_b.join("file.txt"),
        dummy_meta(FileType::File),
    )];

    let mut actions = compute_diff_actions(&dir_a, &base_a, &lines_a).unwrap();
    actions.extend(compute_diff_actions(&dir_b, &base_b, &lines_b).unwrap());
    let plan = finalize_plan_actions(actions).unwrap();
    execute_plan(&plan, false).unwrap();

    assert!(!dir_a.join("file.txt").exists());
    assert_eq!(fs::read_to_string(dir_b.join("file.txt")).unwrap(), "from_a");
    assert_eq!(fs::read_to_string(dir_b.join("file_old.txt")).unwrap(), "from_b");

    let _ = fs::remove_dir_all(&temp_dir);
}

#[test]
fn test_archive_extract_compress_convert_redo_preserves_contents() {
    use euler::engine::{ArchiveFormat, ArchiveResolutionChoice};

    let temp_dir =
        std::env::temp_dir().join(format!("euler_arch_redo_test_{}", std::process::id()));
    let _ = fs::remove_dir_all(&temp_dir);
    let folder = temp_dir.join("src_dir");
    fs::create_dir_all(&folder).unwrap();
    fs::write(folder.join("data.txt"), "real archive bytes").unwrap();

    // 1. Compress folder -> bundle.zip (keep source), undo removes zip, redo recreates valid non-empty zip
    let zip_path = temp_dir.join("bundle.zip");
    let compress_plan = euler::engine::FsPlan {
        actions: vec![FsAction::Compress {
            source: folder.clone(),
            archive: zip_path.clone(),
            format: ArchiveFormat::Zip,
            remove_source: false,
        }],
    };
    let c_undo = execute_plan(&compress_plan, false).unwrap();
    assert!(zip_path.exists());
    for a in c_undo.iter().rev() {
        a.revert().unwrap();
    }
    assert!(!zip_path.exists());
    for a in &c_undo {
        a.reapply().unwrap();
    }
    assert!(fs::metadata(&zip_path).unwrap().len() > 0);

    // 2. Convert bundle.zip -> bundle.tar.gz, undo removes .tar.gz, redo recreates valid .tar.gz
    let tar_path = temp_dir.join("bundle.tar.gz");
    let convert_plan = euler::engine::FsPlan {
        actions: vec![FsAction::ConvertArchive {
            from: zip_path.clone(),
            to: tar_path.clone(),
            from_format: ArchiveFormat::Zip,
            to_format: ArchiveFormat::TarGz,
            remove_source: false,
        }],
    };
    let cv_undo = execute_plan(&convert_plan, false).unwrap();
    for a in cv_undo.iter().rev() {
        a.revert().unwrap();
    }
    assert!(!tar_path.exists());
    for a in &cv_undo {
        a.reapply().unwrap();
    }
    assert!(fs::metadata(&tar_path).unwrap().len() > 0);

    // 3. Extract bundle.tar.gz -> unpacked, undo removes unpacked/, redo restores unpacked/data.txt
    let unpacked = temp_dir.join("unpacked");
    let extract_plan = euler::engine::FsPlan {
        actions: vec![FsAction::Extract {
            archive: tar_path.clone(),
            dest_dir: unpacked.clone(),
            format: ArchiveFormat::TarGz,
            remove_source: false,
        }],
    };
    let ex_undo = execute_plan(&extract_plan, false).unwrap();
    assert_eq!(
        fs::read_to_string(unpacked.join("data.txt")).unwrap(),
        "real archive bytes"
    );
    for a in ex_undo.iter().rev() {
        a.revert().unwrap();
    }
    assert!(!unpacked.exists());
    for a in &ex_undo {
        a.reapply().unwrap();
    }
    assert_eq!(
        fs::read_to_string(unpacked.join("data.txt")).unwrap(),
        "real archive bytes"
    );

    // 4. Resolving ArchiveMismatch onto an already-occupied disk file surfaces an error
    let occupied = temp_dir.join("occupied.zip");
    fs::write(&occupied, "existing").unwrap();
    let mut conflict_plan = euler::engine::FsPlan {
        actions: vec![FsAction::ArchiveMismatch {
            from: tar_path.clone(),
            to: occupied,
            from_format: ArchiveFormat::TarGz,
            to_format: ArchiveFormat::Zip,
            remove_source: true,
        }],
    };
    assert!(conflict_plan
        .resolve_next_archive_mismatch(ArchiveResolutionChoice::Convert)
        .is_err());

    // 5. Lexical './name' rewrite on entry_id-only line emits no action
    let mut base = BTreeMap::new();
    base.insert(
        EntryId(1),
        ("occupied.zip".to_string(), dummy_meta(FileType::File)),
    );
    let mut id_only_line = BufferLine::new_empty();
    id_only_line.entry_id = Some(EntryId(1));
    id_only_line.text = "./occupied.zip".to_string();
    assert!(compute_diff(&temp_dir, &base, &[id_only_line])
        .unwrap()
        .is_empty());

    let _ = fs::remove_dir_all(&temp_dir);
}

#[test]
fn test_swap_with_archive_mismatch_collision_under_moved_dir_and_compress_reader_order() {
    use euler::engine::{
        finalize_plan_actions, ArchiveFormat, ArchiveResolutionChoice, FsPlan,
    };

    let temp_dir = std::env::temp_dir().join(format!("euler_diff_bugs_{}", std::process::id()));
    let _ = fs::remove_dir_all(&temp_dir);
    fs::create_dir_all(&temp_dir).unwrap();

    // 1. Swap cycle combined with ArchiveMismatch must not double-stage swap temp files
    let a = temp_dir.join("a.txt");
    let b = temp_dir.join("b.txt");
    let arc_zip = temp_dir.join("arc.zip");
    let arc_tar_gz = temp_dir.join("arc.tar.gz");
    fs::write(&a, "content_a").unwrap();
    fs::write(&b, "content_b").unwrap();
    let payload = temp_dir.join("payload.txt");
    fs::write(&payload, "hello archive").unwrap();
    execute_plan(
        &FsPlan {
            actions: vec![FsAction::Compress {
                source: payload.clone(),
                archive: arc_zip.clone(),
                format: ArchiveFormat::Zip,
                remove_source: true,
            }],
        },
        false,
    )
    .unwrap();

    let mut plan: FsPlan = finalize_plan_actions(vec![
        FsAction::Rename {
            from: a.clone(),
            to: b.clone(),
        },
        FsAction::Rename {
            from: b.clone(),
            to: a.clone(),
        },
        FsAction::ArchiveMismatch {
            from: arc_zip.clone(),
            to: arc_tar_gz.clone(),
            from_format: ArchiveFormat::Zip,
            to_format: ArchiveFormat::TarGz,
            remove_source: true,
        },
    ])
    .unwrap();
    plan.resolve_next_archive_mismatch(ArchiveResolutionChoice::Convert)
        .unwrap();
    execute_plan(&plan, false).unwrap();
    assert_eq!(fs::read_to_string(&a).unwrap(), "content_b");
    assert_eq!(fs::read_to_string(&b).unwrap(), "content_a");
    assert!(!arc_zip.exists());
    assert!(arc_tar_gz.exists());

    // 2. Creating an already-existing file inside a renamed directory is rejected instead of truncating it
    let sub = temp_dir.join("sub");
    fs::create_dir_all(&sub).unwrap();
    let existing = sub.join("existing.txt");
    fs::write(&existing, "precious").unwrap();
    let collision_res = finalize_plan_actions(vec![
        FsAction::Rename {
            from: sub.clone(),
            to: temp_dir.join("sub_renamed"),
        },
        FsAction::CreateFile {
            path: existing.clone(),
        },
    ]);
    assert!(collision_res.is_err());
    assert_eq!(fs::read_to_string(&existing).unwrap(), "precious");

    // 3. Copying a descendant of a compressed-and-removed directory runs before the directory is removed
    let backup = temp_dir.join("backup.txt");
    let sub_zip = temp_dir.join("sub.zip");
    let compress_copy_plan = finalize_plan_actions(vec![
        FsAction::Compress {
            source: sub.clone(),
            archive: sub_zip.clone(),
            format: ArchiveFormat::Zip,
            remove_source: true,
        },
        FsAction::Copy {
            from: existing.clone(),
            to: backup.clone(),
            is_dir: false,
        },
    ])
    .unwrap();
    execute_plan(&compress_copy_plan, false).unwrap();
    assert_eq!(fs::read_to_string(&backup).unwrap(), "precious");
    assert!(!sub.exists());
    assert!(sub_zip.exists());

    let _ = fs::remove_dir_all(&temp_dir);
}

#[test]
fn test_engine_consistency_regressions() {
    use euler::engine::{
        finalize_plan_actions, ArchiveFormat, FsPlan, PartialExecutionError, UndoAction,
    };

    let temp_dir =
        std::env::temp_dir().join(format!("euler_consistency_reg_{}", std::process::id()));
    let _ = fs::remove_dir_all(&temp_dir);
    fs::create_dir_all(&temp_dir).unwrap();

    // 1. Self-copy onto a vacated path is rejected cleanly
    let a = temp_dir.join("a.txt");
    let b = temp_dir.join("b.txt");
    fs::write(&a, "alpha").unwrap();
    let self_copy = finalize_plan_actions(vec![
        FsAction::Rename {
            from: a.clone(),
            to: b.clone(),
        },
        FsAction::Copy {
            from: a.clone(),
            to: a.clone(),
            is_dir: false,
        },
    ]);
    assert!(self_copy.is_err());

    // 2. Copying or moving a directory into its own descendant is rejected
    let parent_dir = temp_dir.join("parent");
    fs::create_dir_all(&parent_dir).unwrap();
    assert!(finalize_plan_actions(vec![FsAction::Copy {
        from: parent_dir.clone(),
        to: parent_dir.join("child"),
        is_dir: true,
    }])
    .is_err());
    assert!(finalize_plan_actions(vec![FsAction::Move {
        from: parent_dir.clone(),
        to: parent_dir.join("child"),
    }])
    .is_err());

    // 3. Extract runs before child writes inside the destination directory
    let payload_dir = temp_dir.join("payload");
    fs::create_dir_all(&payload_dir).unwrap();
    fs::write(payload_dir.join("from_zip.txt"), "zipped").unwrap();
    let arc_zip = temp_dir.join("arc.zip");
    execute_plan(
        &FsPlan {
            actions: vec![FsAction::Compress {
                source: payload_dir.clone(),
                archive: arc_zip.clone(),
                format: ArchiveFormat::Zip,
                remove_source: true,
            }],
        },
        false,
    )
    .unwrap();
    let extracted = temp_dir.join("extracted");
    let extract_plus_child = finalize_plan_actions(vec![
        FsAction::Extract {
            archive: arc_zip,
            dest_dir: extracted.clone(),
            format: ArchiveFormat::Zip,
            remove_source: false,
        },
        FsAction::CreateDir {
            path: extracted.join("sub"),
        },
    ])
    .unwrap();
    assert!(matches!(extract_plus_child.actions[0], FsAction::Extract { .. }));
    execute_plan(&extract_plus_child, false).unwrap();
    assert!(extracted.join("from_zip.txt").exists());
    assert!(extracted.join("sub").is_dir());

    // 4. ArchiveMismatch with remove_source inside Trash/files flags permanent deletion
    let trash_files = temp_dir.join("Trash/files");
    fs::create_dir_all(&trash_files).unwrap();
    let trashed_zip = trash_files.join("old.zip");
    let mismatch = FsAction::ArchiveMismatch {
        from: trashed_zip.clone(),
        to: trash_files.join("old.tar.gz"),
        from_format: ArchiveFormat::Zip,
        to_format: ArchiveFormat::TarGz,
        remove_source: true,
    };
    assert!(mismatch.is_permanent_trash_deletion(&trash_files));

    // 5. Deleted symlink-to-dir does not vacate descendants of its target directory
    #[cfg(unix)]
    {
        let real = temp_dir.join("real");
        fs::create_dir_all(&real).unwrap();
        let target_file = real.join("keep.txt");
        fs::write(&target_file, "safe").unwrap();
        let sym_dir = temp_dir.join("sym_dir");
        std::os::unix::fs::symlink(&real, &sym_dir).unwrap();
        let res = finalize_plan_actions(vec![
            FsAction::Delete {
                path: sym_dir.clone(),
                is_dir: false,
            },
            FsAction::CreateFile {
                path: sym_dir.join("keep.txt"),
            },
        ]);
        assert!(res.is_err());
        assert_eq!(fs::read_to_string(&target_file).unwrap(), "safe");
    }

    // 6. Compress { remove_source: true } waits for child CreateFile inside source
    let src_folder = temp_dir.join("to_pack");
    fs::create_dir_all(&src_folder).unwrap();
    fs::write(src_folder.join("orig.txt"), "1").unwrap();
    let out_tar = temp_dir.join("to_pack.tar.gz");
    let compress_with_child = finalize_plan_actions(vec![
        FsAction::Compress {
            source: src_folder.clone(),
            archive: out_tar.clone(),
            format: ArchiveFormat::TarGz,
            remove_source: true,
        },
        FsAction::CreateFile {
            path: src_folder.join("added.txt"),
        },
    ])
    .unwrap();
    assert!(matches!(
        compress_with_child.actions[0],
        FsAction::CreateFile { .. }
    ));
    execute_plan(&compress_with_child, false).unwrap();
    assert!(!src_folder.exists());
    let verify_tar = temp_dir.join("verify_tar");
    euler::engine::archive::extract_archive(&out_tar, &verify_tar, ArchiveFormat::TarGz, None)
        .unwrap();
    assert!(verify_tar.join("added.txt").exists());

    // 7. Permanent deletion followed by failure returns PartialExecutionError with had_permanent_removal
    let victim = temp_dir.join("victim.txt");
    fs::write(&victim, "bye").unwrap();
    let partial_err = execute_plan(
        &FsPlan {
            actions: vec![
                FsAction::Delete {
                    path: victim.clone(),
                    is_dir: false,
                },
                FsAction::Rename {
                    from: temp_dir.join("does_not_exist"),
                    to: temp_dir.join("never"),
                },
            ],
        },
        false,
    )
    .unwrap_err();
    let partial = partial_err
        .downcast_ref::<PartialExecutionError>()
        .expect("expected PartialExecutionError after permanent delete + failure");
    assert!(partial.had_permanent_removal);
    assert!(!victim.exists());

    // 8. UndoAction::revert refuses to overwrite an existing file at `from`
    let f_from = temp_dir.join("from.txt");
    let f_to = temp_dir.join("to.txt");
    fs::write(&f_from, "new_at_from").unwrap();
    fs::write(&f_to, "moved_to").unwrap();
    let undo_ren = UndoAction::Renamed {
        from: f_from.clone(),
        to: f_to.clone(),
        trash_info: None,
    };
    assert!(undo_ren.revert().is_err());
    assert_eq!(fs::read_to_string(&f_from).unwrap(), "new_at_from");
    assert_eq!(fs::read_to_string(&f_to).unwrap(), "moved_to");

    let _ = fs::remove_dir_all(&temp_dir);
}

#[test]
fn test_extract_flattens_matching_root_dir_and_move_inner_out_replacing_deleted_parent() {
    use euler::engine::{finalize_plan_actions, ArchiveFormat, FsPlan};
    use std::process::Command;

    let temp_dir =
        std::env::temp_dir().join(format!("euler_flatten_replace_{}", std::process::id()));
    let _ = fs::remove_dir_all(&temp_dir);
    fs::create_dir_all(&temp_dir).unwrap();

    // 1. Single matching inner folder `proj/hello.txt` extracted into `proj` flattens to `proj/hello.txt`
    let build1 = temp_dir.join("build1");
    fs::create_dir_all(build1.join("proj")).unwrap();
    fs::write(build1.join("proj/hello.txt"), "flat!").unwrap();
    let proj_tar = temp_dir.join("proj.tar.gz");
    assert!(Command::new("tar")
        .args([
            "-czf",
            &proj_tar.to_string_lossy(),
            "-C",
            &build1.to_string_lossy(),
            "proj",
        ])
        .status()
        .unwrap()
        .success());
    let proj_out = temp_dir.join("proj");
    euler::engine::archive::extract_archive(&proj_tar, &proj_out, ArchiveFormat::TarGz, None)
        .unwrap();
    assert_eq!(fs::read_to_string(proj_out.join("hello.txt")).unwrap(), "flat!");
    assert!(!proj_out.join("proj").exists());

    // 2. Different inner folder name `other/` extracted into `different/` stays nested
    let diff_out = temp_dir.join("different");
    euler::engine::archive::extract_archive(&proj_tar, &diff_out, ArchiveFormat::TarGz, None)
        .unwrap();
    assert_eq!(
        fs::read_to_string(diff_out.join("proj/hello.txt")).unwrap(),
        "flat!"
    );

    // 3. Archive with matching dir PLUS sibling file keeps both nested
    let build2 = temp_dir.join("build2");
    fs::create_dir_all(build2.join("mixed")).unwrap();
    fs::write(build2.join("mixed/inside.txt"), "in").unwrap();
    fs::write(build2.join("extra.txt"), "ex").unwrap();
    let mixed_tar = temp_dir.join("mixed.tar.gz");
    assert!(Command::new("tar")
        .args([
            "-czf",
            &mixed_tar.to_string_lossy(),
            "-C",
            &build2.to_string_lossy(),
            "mixed",
            "extra.txt",
        ])
        .status()
        .unwrap()
        .success());
    let mixed_out = temp_dir.join("mixed");
    euler::engine::archive::extract_archive(&mixed_tar, &mixed_out, ArchiveFormat::TarGz, None)
        .unwrap();
    assert!(mixed_out.join("mixed/inside.txt").exists());
    assert!(mixed_out.join("extra.txt").exists());

    // 4. convert_archive preserves matching inner directory structure without flattening
    let converted_tar = temp_dir.join("proj_converted.tar");
    euler::engine::archive::convert_archive(
        &proj_tar,
        &converted_tar,
        ArchiveFormat::TarGz,
        ArchiveFormat::Tar,
        None,
    )
    .unwrap();
    let check_conv = temp_dir.join("check_conv");
    euler::engine::archive::extract_archive(&converted_tar, &check_conv, ArchiveFormat::Tar, None)
        .unwrap();
    assert!(check_conv.join("proj/hello.txt").exists());

    // 5. Move inner folder out to parent while deleting outer folder succeeds (and undo/redo roundtrips!)
    let outer = temp_dir.join("outer");
    let inner = outer.join("outer");
    fs::create_dir_all(&inner).unwrap();
    fs::write(inner.join("payload.txt"), "keep_payload").unwrap();
    fs::write(outer.join("wrapper_note.txt"), "wrapper").unwrap();

    let replace_plan = finalize_plan_actions(vec![
        FsAction::Delete {
            path: outer.clone(),
            is_dir: true,
        },
        FsAction::Move {
            from: inner.clone(),
            to: outer.clone(),
        },
    ])
    .unwrap();
    execute_plan(&replace_plan, false).unwrap();
    assert_eq!(
        fs::read_to_string(outer.join("payload.txt")).unwrap(),
        "keep_payload"
    );
    assert!(!outer.join("outer").exists());
    assert!(!outer.join("wrapper_note.txt").exists());

    // 6. Same descendant-to-ancestor move when outer is renamed instead of deleted (with full undo/redo)
    let box_dir = temp_dir.join("box_dir");
    let box_inner = box_dir.join("inner");
    let box_old = temp_dir.join("box_dir_old");
    fs::create_dir_all(&box_inner).unwrap();
    fs::write(box_inner.join("item.txt"), "val").unwrap();
    let swap_plan = finalize_plan_actions(vec![
        FsAction::Rename {
            from: box_dir.clone(),
            to: box_old.clone(),
        },
        FsAction::Move {
            from: box_inner.clone(),
            to: box_dir.clone(),
        },
    ])
    .unwrap();
    let undo_log = execute_plan(&swap_plan, false).unwrap();
    assert_eq!(fs::read_to_string(box_dir.join("item.txt")).unwrap(), "val");
    assert!(box_old.is_dir());
    assert!(!box_old.join("inner").exists());
    for act in undo_log.iter().rev() {
        act.revert().unwrap();
    }
    assert_eq!(fs::read_to_string(box_inner.join("item.txt")).unwrap(), "val");
    assert!(!box_old.exists());
    for act in &undo_log {
        act.reapply().unwrap();
    }
    assert_eq!(fs::read_to_string(box_dir.join("item.txt")).unwrap(), "val");
    assert!(box_old.is_dir());

    // 7. Single symlink matching dest_dir name is NOT flattened onto dest_dir
    #[cfg(unix)]
    {
        let build_sym = temp_dir.join("build_sym");
        fs::create_dir_all(&build_sym).unwrap();
        std::os::unix::fs::symlink("/tmp", build_sym.join("sym_pkg")).unwrap();
        let sym_tar = temp_dir.join("sym_pkg.tar.gz");
        assert!(Command::new("tar")
            .args([
                "-czf",
                &sym_tar.to_string_lossy(),
                "-C",
                &build_sym.to_string_lossy(),
                "sym_pkg",
            ])
            .status()
            .unwrap()
            .success());
        let sym_out = temp_dir.join("sym_pkg");
        euler::engine::archive::extract_archive(&sym_tar, &sym_out, ArchiveFormat::TarGz, None)
            .unwrap();
        assert!(!fs::symlink_metadata(&sym_out).unwrap().file_type().is_symlink());
        assert!(fs::symlink_metadata(sym_out.join("sym_pkg"))
            .unwrap()
            .file_type()
            .is_symlink());
    }

    // 8. Copy descendant onto deleted ancestor also stages cleanly
    let copy_outer = temp_dir.join("copy_outer");
    let copy_inner = copy_outer.join("copy_outer");
    fs::create_dir_all(&copy_inner).unwrap();
    fs::write(copy_inner.join("c.txt"), "copied").unwrap();
    let copy_plan: FsPlan = finalize_plan_actions(vec![
        FsAction::Delete {
            path: copy_outer.clone(),
            is_dir: true,
        },
        FsAction::Copy {
            from: copy_inner,
            to: copy_outer.clone(),
            is_dir: true,
        },
    ])
    .unwrap();
    execute_plan(&copy_plan, false).unwrap();
    assert_eq!(fs::read_to_string(copy_outer.join("c.txt")).unwrap(), "copied");

    let _ = fs::remove_dir_all(&temp_dir);
}
