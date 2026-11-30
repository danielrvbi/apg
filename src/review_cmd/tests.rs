use super::*;

/// Pure in-memory record-list logic of the transient feedback surface.
mod unit {
    use super::*;

    /// `global.constraint.feedback-follows-its-target`: on a whole-tree scan a
    /// Feedback dies with its `Reviews` target — the item and its
    /// `Reviews` edge are removed, every other item and edge survives. A
    /// restricted scan (`whole_tree` false) deletes nothing, however much of
    /// the tree it skipped.
    #[test]
    fn prune_feedback_for_departed_targets_filters_the_record_set() {
        let records = vec![
            Record::Module {
                fqn: "rust.apg".into(),
            },
            Record::Feedback {
                fqn: "foo/feedback-1".into(),
                body: "reviews a departed target".into(),
                status: "open".into(),
                disposition: String::new(),
            },
            Record::Feedback {
                fqn: "foo/feedback-2".into(),
                body: "reviews a still-present target".into(),
                status: "open".into(),
                disposition: String::new(),
            },
            Record::Reviews {
                from: "foo/feedback-1".into(),
                to: "rust.apg.gone".into(),
            },
            Record::Reviews {
                from: "foo/feedback-2".into(),
                to: "rust.apg.here".into(),
            },
        ];
        let departed: BTreeSet<String> = ["rust.apg.gone".to_string()].into_iter().collect();

        let (kept, removed) = prune_feedback_for_departed_targets(&records, &departed, true);
        // Exactly the one item whose target departed, counted once.
        assert_eq!(removed, 1);
        assert_eq!(kept.len(), records.len() - 2);
        // The surviving feedback and its Reviews edge are intact.
        assert!(kept.contains(&Record::Feedback {
            fqn: "foo/feedback-2".into(),
            body: "reviews a still-present target".into(),
            status: "open".into(),
            disposition: String::new(),
        }));
        assert!(kept.contains(&Record::Reviews {
            from: "foo/feedback-2".into(),
            to: "rust.apg.here".into(),
        }));
        // The departed target's feedback and its Reviews edge are gone.
        assert!(!kept.contains(&Record::Feedback {
            fqn: "foo/feedback-1".into(),
            body: "reviews a departed target".into(),
            status: "open".into(),
            disposition: String::new(),
        }));
        assert!(!kept.contains(&Record::Reviews {
            from: "foo/feedback-1".into(),
            to: "rust.apg.gone".into(),
        }));
        // A non-Feedback record is never touched.
        assert!(kept.contains(&Record::Module {
            fqn: "rust.apg".into(),
        }));

        // A restricted scan prunes nothing: the record set comes back whole.
        let (kept_restricted, removed_restricted) =
            prune_feedback_for_departed_targets(&records, &departed, false);
        assert_eq!(removed_restricted, 0);
        assert_eq!(kept_restricted, records);
    }
}
