pub const PCI_VENDOR_INTEL: u16 = 0x8086;
pub const PCI_DEVICE_X550EM_X_SFP: u16 = 0x15AC;
pub const PCI_DEVICE_82599_SFP: u16 = 0x10FB;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mac {
    X552,
    I82599,
}

impl Mac {
    pub fn identify(vendor: u16, device: u16) -> Option<Self> {
        match (vendor, device) {
            (PCI_VENDOR_INTEL, PCI_DEVICE_X550EM_X_SFP) => Some(Self::X552),
            (PCI_VENDOR_INTEL, PCI_DEVICE_82599_SFP) => Some(Self::I82599),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::X552 => "X552",
            Self::I82599 => "82599ES",
        }
    }
}

pub const CTRL: usize = 0x00000;
pub const STATUS: usize = 0x00008;
pub const CTRL_EXT: usize = 0x00018;
pub const ESDP: usize = 0x00020;
pub const AUTOC: usize = 0x042A0;
pub const AUTOC2: usize = 0x042A8;
pub const ANLP1: usize = 0x042B0;
pub const MANC: usize = 0x05820;
pub const FWSM: usize = 0x10148;
pub const FACTPS: usize = 0x10150;
pub const ESDP_TX_DISABLE: u32 = 1 << 3;
pub const AUTOC_RESTART: u32 = 1 << 12;
pub const AUTOC_LMS: u32 = 7 << 13;
pub const AUTOC_SERIAL: u32 = 3 << 13;
pub const AUTOC2_10G_MODE: u32 = 3 << 16;
pub const AUTOC2_SFI: u32 = 2 << 16;
pub const AUTOC2_DISABLED: u32 = 7 << 28;
pub const ANLP1_STATE: u32 = 15 << 16;
pub const MANC_RCV_TCO_EN: u32 = 1 << 17;
pub const FWSM_MODE_MASK: u32 = 0xe;
pub const FWSM_PASSTHROUGH: u32 = 4;
pub const FACTPS_MNGCG: u32 = 1 << 29;
pub const EICR: usize = 0x00800;
pub const EICS: usize = 0x00808;
pub const EIAC: usize = 0x00810;
pub const EITR0: usize = 0x00820;
pub const EIMS: usize = 0x00880;
pub const EIMC: usize = 0x00888;
pub const EIAM: usize = 0x00890;
pub const GPIE: usize = 0x00898;
pub const IVAR0: usize = 0x00900;
pub const IVAR_MISC: usize = 0x00A00;

pub const RDBAL0: usize = 0x01000;
pub const RDBAH0: usize = 0x01004;
pub const RDLEN0: usize = 0x01008;
pub const RDH0: usize = 0x01010;
pub const RDT0: usize = 0x01018;
pub const RXDCTL0: usize = 0x01028;
pub const SRRCTL0: usize = 0x02100;
pub const DCA_RXCTRL0: usize = 0x02200;
pub const RDRXCTL: usize = 0x02F00;
pub const RXCTRL: usize = 0x03000;
pub const RXCSUM: usize = 0x05000;
pub const RFCTL: usize = 0x05008;
pub const FCTRL: usize = 0x05080;
pub const MCSTCTRL: usize = 0x05090;
pub const MRQC: usize = 0x05818;
pub const RETA0: usize = 0x05C00;
pub const RSSRK0: usize = 0x05C80;
pub const ERETA0: usize = 0x0EE80;
pub const PSRTYPE0: usize = 0x05480;
pub const MTA0: usize = 0x05200;
pub const RAL0: usize = 0x05400;
pub const RAH0: usize = 0x05404;
pub const RAL_HIGH0: usize = 0x0A200;
pub const RAH_HIGH0: usize = 0x0A204;
pub const VT_CTL: usize = 0x051B0;

pub const fn ral(index: usize) -> usize {
    if index < 16 {
        RAL0 + index * 8
    } else {
        RAL_HIGH0 + index * 8
    }
}

pub const fn rah(index: usize) -> usize {
    if index < 16 {
        RAH0 + index * 8
    } else {
        RAH_HIGH0 + index * 8
    }
}

pub const TDBAL0: usize = 0x06000;
pub const TDBAH0: usize = 0x06004;
pub const TDLEN0: usize = 0x06008;
pub const TDH0: usize = 0x06010;
pub const TDT0: usize = 0x06018;
pub const TXDCTL0: usize = 0x06028;
pub const MTQC: usize = 0x08120;
pub const SECRXCTRL: usize = 0x08D00;
pub const SECRXSTAT: usize = 0x08D04;
pub const DMATXCTL: usize = 0x04A80;
pub const LINKS: usize = 0x042A4;
pub const HLREG0: usize = 0x04240;
pub const CRCERRS: usize = 0x04000;
pub const ILLERRC: usize = 0x04004;
pub const ERRBC: usize = 0x04008;
pub const RLEC: usize = 0x04040;
pub const GPRC: usize = 0x04074;
pub const BPRC: usize = 0x04078;
pub const MPRC: usize = 0x0407C;
pub const GPTC: usize = 0x04080;
pub const RUC: usize = 0x040A4;
pub const RFC: usize = 0x040A8;
pub const ROC: usize = 0x040AC;
pub const RXNFGPC: usize = 0x041B0;

pub const CTRL_LNK_RST: u32 = 1 << 3;
pub const CTRL_RST: u32 = 1 << 26;
pub const CTRL_RST_MASK: u32 = CTRL_LNK_RST | CTRL_RST;
pub const CTRL_EXT_DRV_LOAD: u32 = 1 << 28;

pub const EICR_LSC: u32 = 1 << 20;
pub const EICR_QUEUE_MASK: u32 = 0xf;
pub const EITR_INTERVAL_SHIFT: u32 = 3;
pub const EITR_CNT_WDIS: u32 = 1 << 31;
pub const GPIE_MSIX_MODE: u32 = 1 << 4;
pub const GPIE_OCD: u32 = 1 << 5;
pub const GPIE_EIAME: u32 = 1 << 30;
pub const GPIE_PBA_SUPPORT: u32 = 1 << 31;
pub const IVAR_VALID: u32 = 0x80;

pub const RXDCTL_ENABLE: u32 = 1 << 25;
pub const RXDCTL_SWFLSH: u32 = 1 << 26;
pub const TXDCTL_ENABLE: u32 = 1 << 25;
pub const TXDCTL_SWFLSH: u32 = 1 << 26;
pub const RXCTRL_RXEN: u32 = 1;
pub const DMATXCTL_TE: u32 = 1;
pub const RXCSUM_PCSD: u32 = 1 << 13;
pub const MRQC_RSSEN: u32 = 1;
pub const MRQC_RSS_IPV4_TCP: u32 = 1 << 16;
pub const MRQC_RSS_IPV4: u32 = 1 << 17;
pub const MRQC_RSS_IPV6: u32 = 1 << 20;
pub const MRQC_RSS_IPV6_TCP: u32 = 1 << 21;
pub const MRQC_RSS_IPV4_UDP: u32 = 1 << 22;
pub const MRQC_RSS_IPV6_UDP: u32 = 1 << 23;
pub const PSRTYPE_RQPL_SHIFT: u32 = 29;
pub const FCTRL_BAM: u32 = 1 << 10;
pub const FCTRL_PMCF: u32 = 1 << 12;
pub const FCTRL_MPE: u32 = 1 << 8;
pub const MCSTCTRL_MFE: u32 = 1 << 2;
pub const SRRCTL_DESCTYPE_ADV_ONEBUF: u32 = 0x02000000;
pub const SRRCTL_BSIZEPKT_SHIFT: u32 = 10;
pub const SRRCTL_BSIZEHDR_256: u32 = 256 << 2;
pub const RDRXCTL_CRCSTRIP: u32 = 1 << 1;
pub const RDRXCTL_AGGDIS: u32 = 1 << 16;
pub const RDRXCTL_RSCFRSTSIZE_MASK: u32 = 0x003E0000;
pub const RDRXCTL_RSCACKC: u32 = 1 << 25;
pub const RDRXCTL_FCOE_WRFIX: u32 = 1 << 26;
pub const RFCTL_RSC_DIS: u32 = 1 << 5;
pub const RFCTL_NFSW_DIS: u32 = 1 << 6;
pub const RFCTL_NFSR_DIS: u32 = 1 << 7;
pub const SECRXCTRL_SECRX_DIS: u32 = 1;
pub const SECRXCTRL_RX_DIS: u32 = 1 << 1;
pub const SECRXSTAT_SECRX_RDY: u32 = 1;
pub const HLREG0_RXCRCSTRP: u32 = 1 << 1;
pub const HLREG0_JUMBOEN: u32 = 1 << 2;
pub const LINKS_UP: u32 = 1 << 30;
pub const LINKS_SPEED_MASK: u32 = 0x30000000;
pub const LINKS_SPEED_10G: u32 = 0x30000000;
pub const LINKS_SPEED_1G: u32 = 0x20000000;
pub const LINKS_SPEED_100M: u32 = 0x10000000;
pub const RAH_AV: u32 = 1 << 31;
pub const PSRTYPE_ALL: u32 = 0x00001330;
pub const RXD_STAT_DD: u32 = 1;
pub const RXD_STAT_EOP: u32 = 1 << 1;
pub const RXD_ERR_FRAME_MASK: u32 = 0x3B000000;
pub const QUEUE_STRIDE: usize = 0x40;
pub const QUEUE_COUNT: usize = 64;
pub const FILTER_ENTRIES: usize = 128;
