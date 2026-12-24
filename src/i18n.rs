use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Lang {
    #[default]
    En,
    Hi,
    Ta,
}

impl Lang {
    pub const fn as_code(self) -> &'static str {
        match self {
            Self::En => "en",
            Self::Hi => "hi",
            Self::Ta => "ta",
        }
    }

    pub fn from_code(code: &str) -> Option<Self> {
        match code.trim().to_ascii_lowercase().as_str() {
            "en" => Some(Self::En),
            "hi" => Some(Self::Hi),
            "ta" => Some(Self::Ta),
            _ => None,
        }
    }

    /// Match explicit customer language-switch commands (normalized lowercase input).
    pub fn from_switch_command(normalized: &str) -> Option<Self> {
        match normalized {
            "english" => Some(Self::En),
            "hindi" | "हिंदी" => Some(Self::Hi),
            "tamil" | "தமிழ்" => Some(Self::Ta),
            _ => None,
        }
    }

    pub const fn welcome(self) -> &'static str {
        match self {
            Self::En => {
                "Welcome to our product catalog! Please type a product name to search, or send *all* to view available products."
            }
            Self::Hi => {
                "हमारे उत्पाद कैटलॉग में आपका स्वागत है! कृपया खोजने के लिए कोई उत्पाद नाम टाइप करें, या सभी उपलब्ध उत्पाद देखने के लिए *all* भेजें।"
            }
            Self::Ta => {
                "எங்கள் தயாரிப்பு பட்டியலுக்கு வருக! தேட ஒரு தயாரிப்பு பெயரை தட்டச்சு செய்யவும், அல்லது அனைத்து தயாரிப்புகளையும் காண *all* என அனுப்பவும்."
            }
        }
    }

    pub const fn lang_changed(self) -> &'static str {
        match self {
            Self::En => "Language changed to English.",
            Self::Hi => "भाषा बदलकर हिंदी कर दी गई है।",
            Self::Ta => "மொழி தமிழுக்கு மாற்றப்பட்டது.",
        }
    }

    pub fn no_results(self, query: &str) -> String {
        match self {
            Self::En => format!("No products found for '{query}'."),
            Self::Hi => format!("'{query}' के लिए कोई उत्पाद नहीं मिला।"),
            Self::Ta => format!("'{query}' க்காக எந்த தயாரிப்பும் கிடைக்கவில்லை."),
        }
    }

    pub fn multiple_results_header(self, count: usize) -> String {
        match self {
            Self::En => format!("Found {count} products"),
            Self::Hi => format!("{count} उत्पाद मिले"),
            Self::Ta => format!("{count} தயாரிப்புகள் கிடைத்தன"),
        }
    }

    pub const fn full_catalog_header(self) -> &'static str {
        match self {
            Self::En => "Full Catalog",
            Self::Hi => "पूरा कैटलॉग",
            Self::Ta => "முழு தயாரிப்பு பட்டியல்",
        }
    }

    pub const fn product_detail_body(self) -> &'static str {
        match self {
            Self::En => "Product detail:",
            Self::Hi => "उत्पाद विवरण:",
            Self::Ta => "தயாரிப்பு விவரம்:",
        }
    }

    pub const fn product_list_body(self) -> &'static str {
        match self {
            Self::En => "Please select a product below:",
            Self::Hi => "कृपया नीचे से एक उत्पाद चुनें:",
            Self::Ta => "கீழே உள்ள தயாரிப்பைத் தேர்ந்தெடுக்கவும்:",
        }
    }

    pub const fn search_results_section_title(self) -> &'static str {
        match self {
            Self::En => "Search Results",
            Self::Hi => "खोज परिणाम",
            Self::Ta => "தேடல் முடிவுகள்",
        }
    }

    pub fn temporary_error(self, support_contact: Option<&str>) -> String {
        let contact = support_contact.map(str::trim).filter(|c| !c.is_empty());
        match (self, contact) {
            (Self::En, Some(c)) => format!(
                "We're experiencing a temporary issue. Please try again in a moment, or contact us: {c}."
            ),
            (Self::En, None) => {
                "We're experiencing a temporary issue. Please try again in a moment.".to_owned()
            }
            (Self::Hi, Some(c)) => format!(
                "हमें अस्थायी तकनीकी समस्या हो रही है। कृपया कुछ देर बाद पुनः प्रयास करें, या हमसे संपर्क करें: {c}।"
            ),
            (Self::Hi, None) => {
                "हमें अस्थायी तकनीकी समस्या हो रही है। कृपया कुछ देर बाद पुनः प्रयास करें।".to_owned()
            }
            (Self::Ta, Some(c)) => format!(
                "தற்போது தற்காலிக தொழில்நுட்ப சிக்கல் உள்ளது. சிறிது நேரம் கழித்து மீண்டும் முயற்சிக்கவும், அல்லது எங்களைத் தொடர்பு கொள்ளவும்: {c}."
            ),
            (Self::Ta, None) => {
                "தற்போது தற்காலிக தொழில்நுட்ப சிக்கல் உள்ளது. சிறிது நேரம் கழித்து மீண்டும் முயற்சிக்கவும்."
                    .to_owned()
            }
        }
    }

    pub const fn sku_label(self) -> &'static str {
        match self {
            Self::En => "SKU",
            Self::Hi => "SKU",
            Self::Ta => "SKU",
        }
    }

    pub const fn price_label(self) -> &'static str {
        match self {
            Self::En => "Price",
            Self::Hi => "कीमत",
            Self::Ta => "விலை",
        }
    }

    pub const fn in_stock_label(self) -> &'static str {
        match self {
            Self::En => "In Stock",
            Self::Hi => "उपलब्ध",
            Self::Ta => "கையிருப்பில் உள்ளது",
        }
    }

    pub const fn out_of_stock_label(self) -> &'static str {
        match self {
            Self::En => "Out of Stock",
            Self::Hi => "स्टॉक समाप्त",
            Self::Ta => "கையிருப்பில் இல்லை",
        }
    }

    pub const fn pay_upi_label(self) -> &'static str {
        match self {
            Self::En => "Pay via UPI",
            Self::Hi => "UPI से भुगतान करें",
            Self::Ta => "UPI மூலம் செலுத்தவும்",
        }
    }

    pub const fn card_list_footer(self) -> &'static str {
        match self {
            Self::En => "Reply with a product name or SKU for full details.",
            Self::Hi => "पूरी जानकारी के लिए उत्पाद का नाम या SKU भेजें।",
            Self::Ta => "முழு விவரங்களுக்கு தயாரிப்பு பெயர் அல்லது SKU அனுப்பவும்.",
        }
    }
}
