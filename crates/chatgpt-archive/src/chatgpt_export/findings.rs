//! What an import could not store or model, by kind.

/// Declares the counts once, with the gap that names each one.
macro_rules! findings {
    ($($field:ident: $gap:literal, $detail:literal;)*) => {
        /// How often each kind of loss was met.
        #[derive(Debug, Default, Clone, PartialEq, Eq)]
        pub(crate) struct Findings {
            $(#[doc = $detail] pub(crate) $field: u64,)*
        }

        impl Findings {
            /// Adds the counts of another part of the same export.
            pub(crate) fn add(&mut self, other: &Self) {
                $(self.$field = self.$field.saturating_add(other.$field);)*
            }

            /// Each count with its name, the kind of its gap and the text of the gap.
            pub(crate) fn entries(
                &self,
            ) -> impl Iterator<Item = (&'static str, u64, &'static str, &'static str)> {
                [$((stringify!($field), self.$field, $gap, $detail),)*].into_iter()
            }
        }
    };
}

findings! {
    unknown_records: "unrecognized_record",
        "Provider records this parser does not recognize were preserved without interpretation.";
    unreadable_records: "unreadable_record",
        "Records that could not be read stay in the raw archive only.";
    unknown_files: "unrecognized_file",
        "Files this parser does not recognize stay in the raw archive only.";
    unreadable_files: "unreadable_file",
        "Damaged files stay in the raw archive only.";
    missing_files: "missing_file",
        "Files were referenced without bytes in the archive.";
    ambiguous_files: "ambiguous_file",
        "Files have several different contents under one id.";
    missing_trees: "missing_message_tree",
        "Conversations came without their messages.";
    unlinked_messages: "unlinked_message",
        "Messages name a parent that is not in their conversation.";
    unreadable_times: "unreadable_time",
        "Times that are no valid instant were left out.";
    replaced_characters: "replaced_character",
        "Characters that no text can hold were replaced.";
    missing_parts: "missing_part",
        "The export lists files that are not in this archive.";
}
