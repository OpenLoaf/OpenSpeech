// 语言学习：译文面板里的点词查询与朗读。译文本身走 ai_refine 的流式翻译，不在这里。
//
// 规则见 docs/language-learning.md。

pub mod lookup;
pub mod speech;

const ERR_NOT_AUTHENTICATED: &str = "not authenticated";
const ERR_NETWORK_UNAVAILABLE: &str = "network_unavailable";
const ERR_UNAUTHORIZED: &str = "unauthorized";
