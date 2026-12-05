use alloy_primitives::{BlockNumber, Bytes};
use reth_db::{
    TableSet,
    table::{Table, TableInfo},
};
use std::fmt;

/// Static key used for spot metadata, as the database is unique to each chain.
/// This may later serve as a versioning key to assist with future database migrations.
pub const SPOT_METADATA_KEY: u64 = 0;

/// Defines HL tables. Unlike reth's `tables!`, the tables are not entries of reth's `Tables`, so
/// their [`Table::TABLE`] stays `None`.
macro_rules! hl_tables {
    ($($(#[$attr:meta])* table $name:ident { type Key = $key:ty; type Value = $value:ty; })*) => {
        $(
            $(#[$attr])*
            pub struct $name {
                _private: (),
            }

            impl fmt::Debug for $name {
                fn fmt(&self, _: &mut fmt::Formatter<'_>) -> fmt::Result {
                    unreachable!("this type cannot be instantiated")
                }
            }

            impl Table for $name {
                const NAME: &'static str = stringify!($name);
                const DUPSORT: bool = false;

                type Key = $key;
                type Value = $value;
            }
        )*

        /// An HL table in the database.
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
        pub enum Tables {
            $(
                #[doc = concat!("The [`", stringify!($name), "`] database table.")]
                $name,
            )*
        }

        impl Tables {
            /// All the HL tables.
            pub const ALL: &'static [Self] = &[$(Self::$name,)*];

            /// Returns the name of the table.
            pub const fn name(&self) -> &'static str {
                match self {
                    $(Self::$name => <$name as Table>::NAME,)*
                }
            }
        }

        impl TableInfo for Tables {
            fn name(&self) -> &'static str {
                self.name()
            }

            fn is_dupsort(&self) -> bool {
                false
            }
        }

        impl TableSet for Tables {
            fn tables() -> Box<dyn Iterator<Item = Box<dyn TableInfo>>> {
                Box::new(Self::ALL.iter().map(|table| Box::new(*table) as Box<dyn TableInfo>))
            }
        }
    };
}

hl_tables! {
    /// Read precompile calls for each block.
    table BlockReadPrecompileCalls {
        type Key = BlockNumber;
        type Value = Bytes;
    }

    /// Spot metadata mapping (EVM address to spot token index).
    /// Uses a constant key since the database is chain-specific.
    table SpotMetadata {
        type Key = u64;
        type Value = Bytes;
    }
}
