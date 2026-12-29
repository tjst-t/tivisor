//! Why something that the guest wants does not happen, and the number that UEFI gives that reason.
//!
//! **This is the only place with these numbers.** 07-variable-interface.md (3.5) has the same table,
//! and says which of them were compared with the text of the UEFI specification.

/// The bit of all errors of UEFI.
const ERROR: u64 = 1 << 63;

macro_rules! reasons {
    ($($(#[$doc:meta])+ $name:ident = $number:literal,)+) => {
        /// A reason. Nothing has changed then.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
        pub(crate) enum Refused {
            $($(#[$doc])+ $name,)+
        }

        impl Refused {
            #[cfg(test)]
            pub(crate) const ALL: &[(&str, Self, u64)] = &[
                $((stringify!($name), Self::$name, $number),)+
            ];

            /// The status code of UEFI.
            pub(crate) fn code(self) -> u64 {
                ERROR | match self {
                    $(Self::$name => $number,)+
                }
            }
        }
    };
}

reasons! {
    /// The request is shorter than its items, or their lengths do not fit into it.
    Length = 4,
    /// A name is empty, has no zero at its end, or has one before that.
    Name = 2,
    /// This function or command does not exist here.
    Function = 3,
    /// There is no such variable, or not in this phase.
    NotFound = 14,
    /// The answer needs more room than the request has.
    Room = 5,
    /// The variable before the next one does not exist.
    Previous = 2,

    /// This combination of attributes makes no sense, or one is unknown.
    Attributes = 2,
    /// The attributes of a kind of signature that TiVisor does not have.
    SignatureKind = 3,
    /// The variable has other attributes.
    OtherAttributes = 2,
    /// Nobody can write this name.
    Reserved = 8,
    /// The change needs a signature.
    Signature = 26,
    /// UEFI defines this variable with other attributes, or with another form of its value.
    Standard = 2,
    /// While the operating system runs, new variables have to stay without power, and it must be able
    /// to read them.
    RuntimeAttributes = 2,
    /// A variable with this name exists, but the operating system cannot see it.
    Hidden = 2,
    /// Variables that get lost without power cannot change while the operating system runs.
    RuntimeVolatile = 8,
    /// Name and value of one variable are too long together.
    VariableSize = 9,
    /// The variables would use too much, or there would be too many.
    Capacity = 9,
    /// The disk of the host has no room for the change.
    NoSpace = 9,
    /// The host could not store the change.
    Device = 7,

    /// A policy or a lock of the firmware prevents the change.
    Locked = 8,
    /// A policy demands or forbids attributes.
    PolicyAttributes = 2,
    /// A policy limits the length of the value.
    PolicySize = 2,
    /// The description of a policy is wrong, or it contradicts itself.
    Policy = 2,
    /// There is a policy for the same variables.
    PolicyExists = 20,
    /// The firmware can add no more policies until the next reset.
    PoliciesClosed = 8,
    /// The firmware can lock no more variables until the next reset.
    LocksClosed = 15,
    /// The policies and locks would use too much, or there would be too many.
    PolicyCapacity = 9,
}
